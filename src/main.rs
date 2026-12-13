use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Parser;
use nix::poll::{poll, PollFd, PollFlags};
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;

use letsnote_wheelpad::config::{Config, ConfigRequest, ConfigSource, LoadedConfig};
use letsnote_wheelpad::detector::CoordinateTransform;
use letsnote_wheelpad::error::{Error, Result};
use letsnote_wheelpad::evdev::{
    GrabAttempt, GrabGuard, GrabbedStartupAction, InputDevice, PhysicalFrame, StartupCoordinator,
    UngrabbedStartupAction,
};
use letsnote_wheelpad::fsm::Action;
use letsnote_wheelpad::proxy::FrameProcessor;
use letsnote_wheelpad::runtime::{InstanceLock, LoopExit, ResumeMonitor, ShutdownSignal};
use letsnote_wheelpad::uinput::{UinputTouchpad, UinputWheel};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "letsnote-wheelpad",
    version,
    about = "Userland daemon: Panasonic Let's Note WheelPad circular touchpad scroll on Linux"
)]
struct Args {
    /// Path to config file. Defaults to $XDG_CONFIG_HOME/letsnote-wheelpad/config.toml.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Override the evdev device path (e.g. /dev/input/event4). Bypasses
    /// the device_name_regex search.
    #[arg(long)]
    device: Option<PathBuf>,

    /// Increase logging verbosity to DEBUG.
    #[arg(long)]
    debug: bool,
}

fn main() {
    let args = Args::parse();
    loop {
        match run(args.clone()) {
            Err(Error::Runtime {
                source: LoopExit::Resumed,
            }) => continue,
            Err(e) => {
                eprintln!("letsnote-wheelpad: {e}");
                std::process::exit(1);
            }
            Ok(()) => break,
        }
    }
}

fn run(args: Args) -> Result<()> {
    let config_request = match args.config {
        Some(path) => ConfigRequest::Explicit(path),
        None => ConfigRequest::ImplicitDefault(Config::default_path()),
    };
    let LoadedConfig { config, source } = Config::load(config_request)?;

    init_tracing(&config, args.debug);

    match source {
        ConfigSource::File(path) => {
            info!(path = %path.display(), "config file loaded");
        }
        ConfigSource::CompiledDefaults { missing_path } => {
            warn!(
                path = %missing_path.display(),
                "implicit config file not found; using compiled defaults"
            );
        }
    }
    debug!(?config, "effective config");

    // Block shutdown signals before any resource is grabbed. signalfd
    // makes signal delivery part of the same poll set as evdev, closing
    // the check-then-sleep lost-wakeup race.
    let mut shutdown = ShutdownSignal::new()?;

    let mut resume = ResumeMonitor::new().map_err(|source| Error::Runtime {
        source: LoopExit::ClockReadFailed { source },
    })?;

    // 1. Open the physical touchpad.
    let device_path = match args.device.or_else(|| config.device.clone()) {
        Some(p) => p,
        None => InputDevice::find_by_name(&config.device_name_regex)?,
    };
    let instance_lock = InstanceLock::acquire(&device_path)?;
    debug!(path = %instance_lock.path().display(), "instance lock acquired");
    info!(path = %device_path.display(), "opening touchpad");
    let input = InputDevice::open(&device_path)?;
    info!(
        x_range = %format!("[{}, {}]", input.abs_x_min, input.abs_x_max),
        y_range = %format!("[{}, {}]", input.abs_y_min, input.abs_y_max),
        center = %format!("({}, {})", input.center_x, input.center_y),
        "touchpad ranges queried"
    );

    // 2. Construct the virtual touchpad BEFORE we grab the physical
    //    pad — it has to read the physical pad's capabilities, and we
    //    want any uinput-creation failure to happen before libinput
    //    loses access. If uinput device creation fails (e.g., missing
    //    kernel module) we exit cleanly without a grab held.
    let mut vtouchpad = UinputTouchpad::create_from_physical(&input.device)?;
    info!("virtual touchpad created");

    // 3. Construct the virtual wheel — same lifecycle considerations.
    let mut vwheel = UinputWheel::create()?;
    info!("virtual wheel created");

    // 4. Do not cut an active physical lifecycle away from its current
    //    consumers. Wait ungrabbed until all contacts and touchpad
    //    buttons are released, then grab and immediately re-query to
    //    reduce the observation/grab race. If input became active in
    //    that window, release the grab and retry. The kernel does not
    //    replay an exclusively delivered touch-down to existing clients,
    //    so that narrow ownership-transition race remains documented.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut startup = StartupCoordinator::default();
    let mut ungrabbed = input;
    // Discard only events already queued while the physical lifecycle
    // still belongs to existing consumers. The FD is nonblocking, so
    // an idle quiescent device proceeds immediately.
    ungrabbed
        .refresh_ungrabbed_state()
        .map_err(|source| Error::EvdevRead { source })?;
    let mut input = loop {
        match shutdown.read_requested() {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(source) => {
                return Err(Error::Runtime {
                    source: LoopExit::SignalReadFailed { source },
                });
            }
        }
        startup_poll_ms(deadline, Instant::now()).map_err(|source| Error::Runtime { source })?;
        match startup.inspect_ungrabbed(&ungrabbed.snapshot()) {
            UngrabbedStartupAction::WaitForQuiescence => {
                info!("waiting for touchpad contacts and buttons to be released");
                match wait_for_startup_change(&mut ungrabbed, &mut shutdown, deadline, &mut resume)
                {
                    Ok(StartupWake::InputChanged) => continue,
                    Ok(StartupWake::RequestedShutdown) => return Ok(()),
                    Err(source) => return Err(Error::Runtime { source }),
                }
            }
            UngrabbedStartupAction::AttemptGrab => match ungrabbed.grab_if_quiescent()? {
                GrabAttempt::Stable(guard) => {
                    let action = startup.inspect_grabbed(&guard.snapshot());
                    debug_assert_eq!(action, GrabbedStartupAction::AcceptStableGrab);
                    break guard;
                }
                GrabAttempt::Retry(next) => {
                    let action = startup.inspect_grabbed(&next.snapshot());
                    debug_assert_eq!(action, GrabbedStartupAction::ReleaseAndRetry);
                    ungrabbed = next;
                }
            },
        }
    };
    info!("physical touchpad grabbed (passthrough mode)");

    // 5. Align the virtual Type B selected slot before any position-only
    //    physical frame can be forwarded.
    let confirmed_snapshot = input.snapshot();
    let confirmed_slot = confirmed_snapshot
        .selected_slot()
        .ok_or_else(|| Error::EvdevState {
            path: device_path.clone(),
            reason: "confirmed quiescent state has no selected MT slot".to_string(),
        })?;
    vtouchpad
        .select_mt_slot(confirmed_slot)
        .map_err(|source| Error::UinputWrite { source })?;

    // 6. Build the algorithm and FSM from the same confirmed quiescent
    //    snapshot. History capacity is fixed at 20
    //    to match Windows WheelPad exactly (D-021-followup).
    let transform = CoordinateTransform::new(config.scroll.coordinate_y_scale);
    let mut processor = FrameProcessor::new(
        input.center_x,
        input.center_y,
        transform,
        config.scroll.minimum_rotation_radius,
        &confirmed_snapshot,
    );

    // 7. Notify systemd only after the grab has been rechecked and all
    //    proxy state is initialized.
    resume.check().map_err(|source| Error::Runtime { source })?;
    startup.mark_processor_initialized();
    debug_assert!(startup.may_notify_ready());
    if let Err(e) = sd_notify_ready() {
        warn!("sd_notify Ready failed (acceptable outside systemd): {e}");
    }

    // 8. Main loop.
    let exit = run_event_loop(
        &mut input,
        &mut vtouchpad,
        &mut vwheel,
        &mut processor,
        &mut shutdown,
        &config,
        resume,
    );
    info!(reason = %exit, "input loop stopped");
    if exit.is_success() {
        Ok(())
    } else {
        Err(Error::Runtime { source: exit })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupWake {
    InputChanged,
    RequestedShutdown,
}

// Share one deadline across input events, interrupted polls and grab retries.
fn startup_poll_ms(deadline: Instant, now: Instant) -> std::result::Result<i32, LoopExit> {
    if now >= deadline {
        return Err(LoopExit::StartupTimeout);
    }
    Ok((deadline - now).as_millis().clamp(1, 1000) as i32)
}

#[test]
fn startup_activity_does_not_extend_deadline() {
    let deadline = Instant::now() + Duration::from_secs(5);
    assert_eq!(
        startup_poll_ms(deadline, deadline - Duration::from_secs(3)).unwrap(),
        1000
    );
    assert_eq!(
        startup_poll_ms(deadline, deadline - Duration::from_micros(1)).unwrap(),
        1
    );
    assert!(matches!(
        startup_poll_ms(deadline, deadline),
        Err(LoopExit::StartupTimeout)
    ));
}

fn wait_for_startup_change(
    input: &mut InputDevice,
    shutdown: &mut ShutdownSignal,
    deadline: Instant,
    resume: &mut ResumeMonitor,
) -> std::result::Result<StartupWake, LoopExit> {
    let raw_fd = input.device.as_raw_fd();
    loop {
        let (input_revents, signal_revents) = {
            // SAFETY: raw_fd remains owned by `input.device` throughout
            // this poll call and is not accessed through another owner.
            let borrowed = unsafe { BorrowedFd::borrow_raw(raw_fd) };
            let signal_fd = shutdown.fd().as_fd();
            let mut fds = [
                PollFd::new(&borrowed, PollFlags::POLLIN),
                PollFd::new(&signal_fd, PollFlags::POLLIN),
            ];
            let result = poll(&mut fds, startup_poll_ms(deadline, Instant::now())?);
            resume.check()?;
            match result {
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(source) => return Err(LoopExit::PollFailed { source }),
            }
            (
                fds[0].revents().unwrap_or_else(PollFlags::empty),
                fds[1].revents().unwrap_or_else(PollFlags::empty),
            )
        };

        if signal_revents.contains(PollFlags::POLLIN) {
            match shutdown.read_requested() {
                Ok(true) => return Ok(StartupWake::RequestedShutdown),
                Ok(false) => {}
                Err(source) => return Err(LoopExit::SignalReadFailed { source }),
            }
        }
        if signal_revents.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL)
        {
            return Err(LoopExit::SignalReadFailed {
                source: nix::errno::Errno::EIO,
            });
        }
        if input_revents.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
            return Err(LoopExit::InputDisconnected {
                source: std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!("startup poll reported {input_revents:?}"),
                ),
            });
        }
        if input_revents.contains(PollFlags::POLLIN) {
            return match input.refresh_ungrabbed_state() {
                Ok(()) => Ok(StartupWake::InputChanged),
                Err(source) if source.raw_os_error() == Some(libc::ENODEV) => {
                    Err(LoopExit::InputDisconnected { source })
                }
                Err(source) => Err(LoopExit::InputReadFailed { source }),
            };
        }
    }
}

fn run_event_loop(
    input: &mut GrabGuard,
    vtouchpad: &mut UinputTouchpad,
    vwheel: &mut UinputWheel,
    processor: &mut FrameProcessor,
    shutdown: &mut ShutdownSignal,
    config: &Config,
    mut resume: ResumeMonitor,
) -> LoopExit {
    let raw_fd = input.device.as_raw_fd();
    let mut routed_events = Vec::new();
    loop {
        let (input_revents, signal_revents) = {
            // SAFETY: raw_fd is owned by `input.device` which outlives
            // this poll call; no access occurs through the borrowed FD.
            let borrowed = unsafe { BorrowedFd::borrow_raw(raw_fd) };
            let signal_fd = shutdown.fd().as_fd();
            let mut fds = [
                PollFd::new(&borrowed, PollFlags::POLLIN),
                PollFd::new(&signal_fd, PollFlags::POLLIN),
            ];
            let result = poll(&mut fds, 1_000);
            // Check before consuming queued input or synthesizing a frame:
            // both physical and virtual contact states may predate suspend.
            if let Err(exit) = resume.check() {
                return exit;
            }
            match result {
                Ok(0) => {
                    if !processor.is_scrolling() {
                        continue;
                    }
                    let frame = match input.reconcile_liveness_frame() {
                        Ok(frame) => frame,
                        Err(source) => return LoopExit::InputReadFailed { source },
                    };
                    if let Some(exit) = process_and_emit(
                        &frame,
                        processor,
                        &config.scroll,
                        vtouchpad,
                        vwheel,
                        &mut routed_events,
                    ) {
                        return exit;
                    }
                    continue;
                }
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(source) => return LoopExit::PollFailed { source },
            }
            (
                fds[0].revents().unwrap_or_else(PollFlags::empty),
                fds[1].revents().unwrap_or_else(PollFlags::empty),
            )
        };

        if signal_revents.contains(PollFlags::POLLIN) {
            match shutdown.read_requested() {
                Ok(true) => return LoopExit::RequestedShutdown,
                Ok(false) => {}
                Err(source) => return LoopExit::SignalReadFailed { source },
            }
        }
        if signal_revents.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL)
        {
            return LoopExit::SignalReadFailed {
                source: nix::errno::Errno::EIO,
            };
        }

        if input_revents.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
            return LoopExit::InputDisconnected {
                source: std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!("poll reported {input_revents:?}"),
                ),
            };
        }
        if !input_revents.contains(PollFlags::POLLIN) {
            continue;
        }

        let frames = match input.poll_frames() {
            Ok(fs) => fs,
            Err(source) if source.raw_os_error() == Some(libc::ENODEV) => {
                return LoopExit::InputDisconnected { source };
            }
            Err(source) => return LoopExit::InputReadFailed { source },
        };

        if frames.is_empty() {
            // No SYN_REPORT in this fetch (events were only partial).
            continue;
        }

        for pf in frames {
            if let Some(exit) = process_and_emit(
                &pf,
                processor,
                &config.scroll,
                vtouchpad,
                vwheel,
                &mut routed_events,
            ) {
                return exit;
            }
        }
    }
}

fn process_and_emit(
    frame: &PhysicalFrame,
    processor: &mut FrameProcessor,
    scroll: &letsnote_wheelpad::config::Scroll,
    vtouchpad: &mut UinputTouchpad,
    vwheel: &mut UinputWheel,
    routed_events: &mut Vec<evdev::InputEvent>,
) -> Option<LoopExit> {
    let action = match processor.process_frame(frame, scroll, routed_events) {
        Ok(action) => action,
        Err(source) => return Some(LoopExit::InputReadFailed { source }),
    };
    match action {
        Action::None => {}
        Action::EmitWheelV(ticks) => {
            if let Err(source) = vwheel.emit_v(ticks) {
                return Some(LoopExit::VirtualWheelFailed { source });
            }
            debug!(ticks, "emit vertical");
        }
        Action::EmitWheelH(ticks) => {
            if let Err(source) = vwheel.emit_h(ticks) {
                return Some(LoopExit::VirtualWheelFailed { source });
            }
            debug!(ticks, "emit horizontal");
        }
    }
    if let Err(source) = vtouchpad.forward(routed_events) {
        return Some(LoopExit::VirtualTouchpadFailed { source });
    }
    None
}

fn init_tracing(config: &Config, debug_flag: bool) {
    let level = if debug_flag {
        "debug".to_string()
    } else {
        config.log.level.clone()
    };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("letsnote_wheelpad={level}")));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}

fn sd_notify_ready() -> std::io::Result<()> {
    use libsystemd::daemon::{notify, NotifyState};
    notify(false, &[NotifyState::Ready])
        .map(|_| ())
        .map_err(|e| std::io::Error::other(e.to_string()))
}
