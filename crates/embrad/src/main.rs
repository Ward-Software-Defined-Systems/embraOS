//! embrad — PID 1 init for embraOS.
//!
//! Boot sequence:
//! 1. Install the panic hook and have the kernel hand Ctrl+Alt+Del over; a
//!    clock earlier than the image's build time resumes from the last time
//!    this machine saved, or from the build time (`clock.rs`). PID 1 only
//! 2. Mount pseudo-filesystems
//! 3. Verify partition mounts
//! 4. Scrub the environment the kernel handed over (PID 1 only), read the
//!    kernel line once, set the environment every service inherits (one
//!    thread, no runtime yet); start the loads of the GPU modules a display
//!    controller asks for (a normal boot of PID 1, `gpu.rs`); then the
//!    network: every card asked for a lease, a wait for a first address, a
//!    thread that keeps the cards from then on (PID 1 only, `net.rs`); then
//!    the time from a time server (PID 1 only), before anything dates a file
//!    or a certificate
//! 5. A maintenance mode (`embra.mode=`) runs its job and reboots; a job a
//!    session scheduled (`/embra/state/next-boot`) runs first; otherwise
//!    start services in dependency order
//!    A trial boot (`embra.trial=1`) snapshots STATE and DATA first; the
//!    GPU modules' loads are waited for, 30 seconds at most, and NVIDIA's
//!    device nodes made, before the display console looks for a card
//! 6. Verify soul (HALT on failure)
//! 7. Confirm a trial boot, or mark a slot that was started by hand, on the
//!    ESP; publish the boot status
//! 8. Enter reconciliation loop
//!
//! PID 1 never exits. A fatal boot error and a panic both end in
//! `supervisor::halt_system`, with the reason written to
//! `/embra/state/halt_reason` on STATE, where the intelligence can read it
//! with `file_read` and the operator by loop-mounting the partition. An
//! exit of PID 1 is a kernel panic ("Attempted to kill init!") with the
//! reason lost in the kernel log. In development mode (not PID 1) a fatal
//! error is returned as before.

mod boot;
mod ca_bundle;
mod clock;
mod console;
mod credentials;
mod display;
mod doors;
mod gpu;
mod modes;
mod mount;
mod native_model;
mod qnm;
mod reconcile;
mod net;
mod wifi;
mod supervisor;
mod swarm;

use anyhow::Result;
use embra_boot::{BootMode, Cmdline, Release};
use tracing::{error, info, warn};

use supervisor::{halt_system, reboot_system, stop_machine, Stop, HALT_REASON_PATH};

fn main() -> Result<()> {
    init_logging();

    let pid = std::process::id();
    if pid == 1 {
        install_panic_hook();
        boot::take_ctrl_alt_del();
    }

    // Step 1.5: the clock's floor, before anything is dated. The kernel
    // took the time from the hardware clock; one that reads earlier than
    // this image was built has certainly lost its time (a board whose clock
    // battery ran down) and resumes from the last time this machine saved
    // on STATE, which embra-init has mounted, or from the build time. PID 1
    // only: in development the host's clock is not embrad's to set.
    let release = Release::read().ok();
    let built = release.as_ref().and_then(Release::built_unix);
    let floored = if pid == 1 {
        let saved = embra_boot::clock::read_saved_time(std::path::Path::new(embra_boot::clock::LAST_KNOWN_PATH));
        clock::apply_floor(&clock::ThisMachine, built, saved)
    } else {
        None
    };

    // The mounts and the environment come before the runtime: one thread
    // runs here, which is what makes the `set_var` calls in
    // `supervisor::prepare_environment` sound (#29). A failure is a halt
    // with its reason, as below.
    let cmdline = match prepare(pid) {
        Ok(c) => c,
        Err(e) if pid == 1 => halt_system(&fatal_reason(&e)),
        Err(e) => return Err(e),
    };

    // The boot mode: a menu entry's job, or the services. An unknown value
    // is a normal boot under an error line, never a halt. The encryption's
    // mark, which embra-init leaves under the /run it mounted, makes this
    // an encryption boot whatever the line says.
    let mode = match cmdline.mode() {
        Ok(m) => m,
        Err(e) => {
            error!("{e}; booting normally");
            BootMode::Normal
        }
    };
    let mark = modes::read_encryption_mark(std::path::Path::new(embra_boot::luks::RESUME_MARK));
    if let Some(m) = &mark {
        info!("the encryption's mark is there ({m:?}): this boot runs the encryption");
    }
    let mode = modes::mode_for(mode, mark.as_ref());

    // Step 4.1: the GPU modules a display controller of the machine asks
    // for (NVIDIA's, Intel's xe), started now and waited for before the
    // services, so that the display console finds the card they bring; the
    // network and the clock come up meanwhile. A normal boot of PID 1
    // only; `embra.gpu=0` loads none (`gpu.rs`).
    let mut gpus = gpu::ThisMachine::new();
    let gpu_loading = if gpu::loads_at_this_boot(pid == 1, mode, cmdline.gpu_modules()) { gpu::start(&mut gpus) } else { None };

    // Step 4.2: the network. Every card the kernel has is brought up and
    // asked for a lease, and the boot waits for a first address on any of
    // them, ten seconds at most; a keeper thread then follows the cards for
    // the life of the boot, in a maintenance boot too (`net.rs`). After the
    // environment is set, since a thread starts here. PID 1 only.
    // The driver of a Wi-Fi card is loaded here too, and a stored Wi-Fi
    // network is waited for a little longer (`wifi.rs`); `embra.wifi=0`
    // loads no wireless driver.
    let network = if pid == 1 { net::bring_up(cmdline.wifi()) } else { net::Summary::default() };

    boot::write_status(&cmdline, mode, &boot::Confirmed::Pending, None, release.as_ref());

    let mut clock_at_boot = None;
    // Step 4.5: the time from a time server, now that the network is up
    // and before anything depends on it: a maintenance job's download, a
    // snapshot's name, the database, the certificate authority trustd makes
    // on a first boot. One request, a bounded wait, never fatal; the
    // outcome is the record the banner and the brain read. The environment
    // is set by now, so the thread the lookup runs on meets no `set_var`.
    if pid == 1 {
        // Whom to ask: the kernel line's server for this boot, else the
        // operator's (`/network time`), else the time servers the leases
        // name and then the default.
        let kernel = clock::Kernel::from(cmdline.time_server());
        // Settings that cannot be read may say that nobody is to be asked.
        let (targets, unread) = match clock::whom_to_ask(&kernel, std::path::Path::new(embra_boot::net_settings::SETTINGS_PATH), &network.leases) {
            Ok(targets) => (targets, None),
            Err(why) => (clock::targets(&kernel, &Default::default(), &network.leases), Some(why)),
        };
        // An address the operator set stands on a card whose link may still
        // be coming up: it has the time the question would have.
        let asks = unread.is_none() && targets.as_ref().is_some_and(|targets| !targets.is_empty());
        let no_link = network.no_link && !(asks && !network.leases.is_empty() && net::a_link_within(clock::FETCH_WAIT));
        let missing = clock::network_missing(network.cards, network.leases.len(), network.any_link, no_link).or(unread.as_deref());
        // What the network had counted before this request left: a first
        // address that comes after it brings the keeper's first check.
        let network_events = net::events();
        let status = clock::sync_at_boot_from(&clock::ThisMachine, targets.as_deref(), floored, built, missing);
        if let Err(e) = status.write() {
            warn!("the clock's record could not be written to {}: {e}", embra_boot::clock::STATUS_PATH);
        }
        clock_at_boot = Some((status, kernel, network_events));
        // The clock as it stands now is the first save of this boot: a time
        // server's, the hardware clock's, or the floor's.
        clock::save_to_state(built);
    }

    // Step 5: a menu entry's job, or what a session scheduled for this boot
    // (the marker, taken before it is acted on), before any service and
    // before the runtime: stdio is still the console here.
    let scheduled = if mode == BootMode::Normal { modes::take_marker() } else { Ok(None) };
    match modes::resolve(mode, scheduled) {
        modes::Decision::Services => {}
        modes::Decision::Unread { why } => {
            if pid == 1 {
                halt_system(&modes::unread_marker_reason(&why));
            }
            return Ok(());
        }
        modes::Decision::SnapshotThenServices { label } => modes::run_scheduled_snapshot(&label),
        modes::Decision::RestoreThenReboot { name } => {
            if modes::run_scheduled_restore(&name) {
                if pid == 1 {
                    reboot_system();
                }
                return Ok(());
            }
        }
        modes::Decision::FinishRestore { name } => {
            let finished = modes::finish_restore(&name);
            if pid == 1 {
                if let Err(why) = finished {
                    halt_system(&modes::unfinished_restore_reason(&name, &why));
                }
                reboot_system();
            }
            return Ok(());
        }
        modes::Decision::Maintenance(m) => {
            let knobs = modes::InstallKnobs {
                install: cmdline.install_disk(),
                upgrade: cmdline.upgrade_disk(),
                allow_downgrade: cmdline.allow_downgrade(),
                accept_license: cmdline.license_accepted(),
            };
            let finished = modes::run_maintenance(m, knobs);
            if pid == 1 {
                if !finished && let Some(modes::EncryptionMark::Volumes(why)) = &mark {
                    halt_system(&modes::encryption_halt_reason(why));
                }
                reboot_system();
            }
            return Ok(());
        }
    }

    // Step 5.2: a boot from the menu's "Forget the console passphrase" entry
    // (`embra.loginreset=1`) removes the console login's record before any
    // console can read it, and says so on both consoles.
    if pid == 1 {
        let outcome = boot::forget_console_login(&cmdline, std::path::Path::new(embra_boot::console_login::DIR));
        if let Some(line) = boot::login_reset_line(&outcome) {
            console::emit(&format!("[embrad] {line}"));
        }
        match outcome {
            boot::LoginReset::Failed(why) => warn!("the console login's record could not be removed: {why}"),
            boot::LoginReset::Removed => info!("the console login's record was removed (embra.loginreset=1)"),
            boot::LoginReset::NotAsked | boot::LoginReset::NoneThere => {}
        }
    }

    // Step 5.3: DATA grows to its disk's end when a gibibyte or more follows
    // it (the installer's disk, a VM disk enlarged since), before any
    // service touches it; nothing is said unless it grew or failed.
    if pid == 1 {
        modes::run_grow_data();
    }

    // Step 5.5: a trial boot snapshots STATE and DATA before any service,
    // so the previous release has a consistent copy to come back to once
    // the new brain has migrated the knowledge graph. A snapshot that cannot
    // be taken halts: the try is counted, GRUB falls back, nothing changed.
    if cmdline.trial() && pid == 1 {
        let version = Release::read().map(|r| r.version).unwrap_or_else(|_| "unknown".into());
        let staging = boot::staging_of_this_trial();
        if let Err(reason) = modes::run_trial_snapshot(&version, staging.as_deref()) {
            halt_system(&format!(
                "pre-update snapshot failed: {reason}; GRUB counts this try and falls back to the previous release when the tries run out"
            ));
        }
    }

    // The clock is checked again while the services run: every hour, and
    // when the network arrives or returns (`clock::keep_checked`, a thread
    // of its own). A maintenance boot has done its job and restarted by now.
    if let Some((status, kernel, network_events)) = clock_at_boot {
        clock::keep_checked(status, kernel, built, network_events);
    }

    // Step 5.7: the GPU modules started at step 4.1 have loaded and their
    // cards are there, or the wait has run out (`embra_boot::gpu::SETTLE`
    // from their start); NVIDIA's device nodes are made. Before the
    // services: the display console takes its card when it is registered.
    if let Some(loading) = gpu_loading {
        gpu::settle(&mut gpus, loading);
    }

    // The runtime is built by hand, so a failure is a halt with its reason
    // and not an unwinding panic inside `#[tokio::main]`.
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) if pid == 1 => halt_system(&format!("boot failed: tokio runtime: {e}")),
        Err(e) => return Err(e.into()),
    };

    let stop = match runtime.block_on(run(&cmdline, mode, built)) {
        Ok(stop) => stop,
        Err(e) if pid == 1 => halt_system(&fatal_reason(&e)),
        Err(e) => return Err(e),
    };

    if pid == 1 {
        // The services are stopped: the clock is saved once more, so the
        // boot that follows loses none of this one's time.
        clock::save_to_state(built);
        // PID 1 never exits: the machine restarts or is powered off, as the
        // signal asked (`reconcile::run`).
        stop_machine(stop);
    }

    Ok(())
}

/// Steps 2 to 4 of the boot, synchronous and before the runtime: the
/// pseudo-filesystems (PID 1 only), the partition mounts, the scrub of the
/// inherited environment (PID 1 only), the kernel line, the environment.
fn prepare(pid: u32) -> Result<Cmdline> {
    info!("embrad starting as PID {}", pid);

    if pid != 1 {
        warn!("embrad is not PID 1 (pid={}). Running in development mode.", pid);
        // In development mode, skip filesystem mounts but still run services.
        // This allows testing the supervisor without being actual PID 1.
    }

    // Step 2: Mount pseudo-filesystems
    if pid == 1 {
        info!("Mounting pseudo-filesystems");
        mount::mount_pseudofs().map_err(|e| {
            error!("Failed to mount pseudo-filesystems: {}", e);
            e
        })?;
    }

    // Step 3: Verify partition mounts
    info!("Verifying partition mounts");
    mount::verify_partitions().map_err(|e| {
        error!("Partition verification failed: {}", e);
        e
    })?;

    // Step 3.5: an empty engine marker on DATA is the trace of a stop before
    // the first boot's writes reached the disk; it is removed so the
    // database writes it again instead of refusing to open.
    let db_dir = std::path::Path::new(supervisor::DATABASE_DIR);
    match boot::remove_empty_engine_marker(db_dir) {
        Ok(true) => warn!(
            "removed the empty engine marker {}/{}: the machine stopped before the first boot's writes reached the disk; the database writes it again",
            db_dir.display(), boot::ENGINE_MARKER
        ),
        Ok(false) => {}
        Err(e) => warn!("the engine marker under {} could not be checked: {e}", db_dir.display()),
    }

    // Step 4: As PID 1, drop what the kernel handed over in the environment
    // (every `KEY=value` on the boot line that is not a dotted parameter
    // lands there): the line carries `embra.*` knobs and never a provider
    // key. Then the kernel line, read once, and the environment every
    // service inherits (TZ, the operator CA trust). The ephemeral tmpfs the
    // CA bundle is written to exists now.
    if pid == 1 {
        supervisor::scrub_boot_environment();
        // Before any service, and so before any program of another user:
        // `/run` and the ephemeral tmpfs are root's alone to write, and in
        // the directories every user may write the kernel follows no link
        // and opens no file that another user left there.
        mount::set_root_modes();
        boot::protect_links();
        // A program lost to a fault is written into the kernel's log from
        // here on: before any service, so that the first one is covered.
        boot::record_fatal_signals();
        // Before any service and any client of one: no client's connection
        // is given a service's port.
        boot::reserve_listened_ports();
        // Before any card is set up: a route over a card without a link is
        // passed by.
        boot::pass_dead_links_by();
        // Before any service: the database's files and the backups are
        // root's alone.
        boot::close_private_dirs();
    }
    let cmdline = Cmdline::read();
    supervisor::prepare_environment();
    Ok(cmdline)
}

/// The services and the reconciliation loop, until a signal asks for the
/// machine to be stopped: what comes back is how (`Stop`), with the services
/// stopped. An `Err` is fatal: PID 1 halts with it as the reason,
/// development mode returns it.
async fn run(cmdline: &Cmdline, mode: BootMode, built: Option<i64>) -> Result<Stop> {
    // Step 5: Start services in dependency order
    info!("Starting services");
    let mut supervisor = supervisor::Supervisor::with_cmdline(cmdline.clone());

    // Define services in dependency order
    supervisor.register_services();

    // The model server's first record, before the brain starts: a request
    // of the brain's then finds a server that is coming, and waits for it,
    // where without a record it took this machine for one without embrad.
    supervisor.announce_model_server();
    // The swarm service's too: the brain reads it for `/swarm` and the web
    // console for the page.
    supervisor.announce_swarm();
    // The QNM service's too: the brain, the web console and the swarm
    // service read it, and none of them dials a service it says is not
    // there.
    supervisor.announce_qnm();

    // Start all services — this calls embra-trustd for soul verification
    // and HALTs the system if it fails. Any other startup failure comes
    // back here and halts PID 1 with its reason.
    supervisor.start_all().await.map_err(|e| {
        error!("Service startup failed: {}", e);
        e
    })?;

    // Step 7: every service is healthy. A trial boot is confirmed on the
    // ESP now, and a slot without the mark of one that came up whole gets
    // it; every boot publishes its status.
    let confirmed = boot::after_services_healthy(cmdline, mode);
    // The ESP's boot menu follows the default slot: the updater puts this
    // slot's own there when this boot is of the default slot (an update's
    // menu arrives with the boot that confirms it). Before the
    // reconciliation loop and its reaper, on a thread of its own: the job is
    // a child that is waited for.
    if boot::menu_is_due(cmdline, &confirmed)
        && let Err(e) = tokio::task::spawn_blocking(modes::run_boot_menu).await
    {
        warn!("the boot menu's job could not be run: {e}");
    }

    info!("All services started. Entering reconciliation loop.");

    // The clock is saved to STATE while the services run, for a boot that
    // finds the hardware clock without its time (`clock.rs`). PID 1 only.
    if std::process::id() == 1 {
        tokio::spawn(clock::keep_saved(built));
    }

    // Step 8: Reconciliation loop (runs forever)
    // Note: embrad's stdout/stderr are already redirected to log file
    // (done in supervisor before spawning embra-console)
    let stop = reconcile::run(&mut supervisor).await;

    // If we get here, we're shutting down
    info!("embrad shutting down");
    supervisor.stop_all().await;
    Ok(stop)
}

/// The panic hook for PID 1. The reason goes to STATE and is synced before
/// anything else: `halt_system` logs through tracing, and a panic raised
/// inside the subscriber must not re-enter it before the reason is on disk.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let reason = panic_reason(
            info.payload_as_str(),
            info.location().map(|l| (l.file(), l.line())),
        );
        let _ = std::fs::write(HALT_REASON_PATH, &reason);
        // SAFETY: sync(2) takes no arguments and cannot fail.
        unsafe { libc::sync() };
        halt_system(&reason);
    }));
}

/// The halt reason for a panic: its message and where it was raised.
fn panic_reason(message: Option<&str>, location: Option<(&str, u32)>) -> String {
    let message = message.unwrap_or("no message");
    match location {
        Some((file, line)) => format!("panic: {message} ({file}:{line})"),
        None => format!("panic: {message}"),
    }
}

/// The halt reason for a fatal boot error: the error with its context chain.
fn fatal_reason(e: &anyhow::Error) -> String {
    format!("boot failed: {e:#}")
}

fn init_logging() {
    // stdout (the console until the log redirect, the log file after) and,
    // during the boot phase, the display (`console::BootLog`).
    // `try_init`: a subscriber already set must not panic PID 1.
    let _ = tracing_subscriber::fmt()
        .with_target(true)
        .with_level(true)
        .with_ansi(false) // No ANSI in kernel log
        .with_writer(console::BootLog)
        // The subscriber never prints its own complaint to stderr: on PID 1
        // a print to a console that refuses it would be a panic.
        .log_internal_errors(false)
        .try_init();
}

#[cfg(test)]
mod halt_reason_tests {
    use super::{fatal_reason, panic_reason};

    #[test]
    fn panic_reason_names_the_message_and_the_location() {
        assert_eq!(
            panic_reason(Some("mount failed"), Some(("crates/embrad/src/mount.rs", 42))),
            "panic: mount failed (crates/embrad/src/mount.rs:42)"
        );
        assert_eq!(panic_reason(Some("x"), None), "panic: x");
        assert_eq!(panic_reason(None, None), "panic: no message");
    }

    #[test]
    fn a_fatal_boot_error_is_a_halt_reason_with_its_chain() {
        let e = anyhow::anyhow!("No such file or directory").context("mount /embra/state");
        assert_eq!(fatal_reason(&e), "boot failed: mount /embra/state: No such file or directory");
    }
}
