//! `omafanctrld` — the privileged `omafanctrl` daemon.
//!
//! Runs as a systemd system service, owns the EC file handle, runs the control
//! loop, and exposes the control API over the D-Bus system bus.
//!
//! The daemon is the only component that writes to the EC. It holds a
//! [`Watchdog`](omafanctrl_core::engine::Watchdog) that reverts the fan to BIOS
//! auto control when the process exits or panics; the systemd unit adds an
//! `ExecStopPost` safety net (`omafanctrld --revert`) for `kill -9`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use omafanctrl_core::config::{Config, General};
use omafanctrl_core::daemon::Daemon;
use omafanctrl_core::dbus::{self, Control, State};
use omafanctrl_core::ec::{AccessMode, Ec, FileBackend};
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

/// The default configuration path.
const DEFAULT_CONFIG_PATH: &str = "/etc/omafanctrl/TPFanControl.ini";

/// The default telemetry sampling interval, in milliseconds.
///
/// Telemetry drives the GUI temperature history independently of the
/// fan-control cadence. See `docs/profiling.md` for the idle-cost trade-off.
const DEFAULT_TELEMETRY_INTERVAL_MS: u64 = 250;

/// Command-line arguments for the daemon.
#[derive(Debug, Parser)]
#[command(name = "omafanctrld", version, about = "omafanctrl fan control daemon")]
struct Args {
    /// Path to the TPFanCtrl2-compatible configuration file.
    #[arg(long, short, default_value = DEFAULT_CONFIG_PATH)]
    config: PathBuf,

    /// Control-loop interval, in seconds.
    ///
    /// Overrides the `[General] Cycle` setting. When omitted, the daemon uses
    /// `Cycle` from the configuration file and picks up changes on reload.
    #[arg(long)]
    interval: Option<u64>,

    /// Telemetry sampling interval, in milliseconds.
    ///
    /// Telemetry drives the GUI temperature history. A larger value reduces
    /// idle CPU wakeups at the cost of a less responsive history.
    #[arg(long, default_value_t = DEFAULT_TELEMETRY_INTERVAL_MS)]
    telemetry_interval_ms: u64,

    /// Revert the fan to BIOS auto control and exit.
    ///
    /// Used by the systemd unit's `ExecStopPost` as a safety net for `kill -9`.
    #[arg(long)]
    revert: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    init_tracing();

    if args.revert {
        return revert_to_bios_auto();
    }

    // Startup file and EC access are synchronous (config read/parse plus a
    // slow, contended EC open). Run them on the blocking pool so the async
    // runtime is never stalled by storage or EC latency. Daemon construction
    // also reads the config file to prime the watcher, so it runs here too.
    let config = tokio::task::spawn_blocking({
        let path = args.config.clone();
        move || load_config(&path)
    })
    .await
    .context("configuration loader task panicked")?;
    let backend = tokio::task::spawn_blocking(|| FileBackend::open(AccessMode::ReadWrite))
        .await
        .context("EC open task panicked")?
        .context("failed to open the EC; is `ec_sys write_support=1` loaded?")?;
    let ec = Ec::new(backend);

    let daemon = tokio::task::spawn_blocking({
        let config_path = args.config.clone();
        move || Daemon::new(ec, config, config_path)
    })
    .await
    .context("daemon construction task panicked")?
    .with_telemetry_interval(Duration::from_millis(args.telemetry_interval_ms.max(1)));
    let control = Control::new(daemon.control_service());

    let connection = dbus::serve(control)
        .await
        .context("failed to serve the D-Bus interface on the system bus")?;
    tracing::info!(name = dbus::BUS_NAME, "serving the control interface");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Forward state and configuration changes as D-Bus signals.
    let signal_task = tokio::spawn(forward_signals(
        connection.clone(),
        daemon.state_receiver(),
        daemon.config_receiver(),
    ));

    // Run the control loop. On every exit path `run` hands the fan back to
    // BIOS auto control via the watchdog; the clean-shutdown revert runs on
    // Tokio's blocking pool, and the armed `Watchdog` drop is the panic/kill
    // safety net.
    // `None` means "use `[General] Cycle`", re-read from the live config by the
    // control loop on every iteration so config reloads take effect.
    let interval = args
        .interval
        .map(|seconds| Duration::from_secs(seconds.max(1)));
    let mut loop_task = tokio::spawn(async move { daemon.run(interval, shutdown_rx).await });

    tokio::select! {
        result = shutdown_signal() => {
            // Signal-handler installation failures are reported through
            // `main`'s `Result` instead of panicking inside the future.
            result.context("failed to install the shutdown signal handlers")?;
            tracing::info!("shutting down");
            let _ = shutdown_tx.send(true);
        }
        result = &mut loop_task => {
            // The loop ended without a shutdown request. Surface the error so
            // the process exits non-zero and systemd's `Restart=on-failure`
            // can restart the daemon instead of leaving it answering D-Bus
            // with stale data.
            result.context("control loop task failed")??;
            anyhow::bail!("control loop stopped unexpectedly");
        }
    }

    let result = loop_task.await.context("control loop task failed")?;
    signal_task.abort();
    result?;
    Ok(())
}

/// Initialise tracing from `RUST_LOG`, defaulting to `info`.
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Load the configuration, falling back to defaults on error.
fn load_config(path: &Path) -> Config {
    match Config::from_file(path) {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(
                %error,
                path = %path.display(),
                "failed to load configuration; using defaults"
            );
            // Fail safe: start in BIOS mode rather than Smart. The built-in
            // defaults include a usable Smart mode, but when the user's own
            // thresholds cannot be parsed, firmware control is the safer
            // choice until the configuration is fixed.
            Config {
                general: General {
                    active: 0,
                    ..General::default()
                },
                ..Config::default()
            }
        }
    }
}

/// Open the EC and hand the fan back to the firmware.
fn revert_to_bios_auto() -> Result<()> {
    let backend = FileBackend::open(AccessMode::ReadWrite)
        .context("failed to open the EC for the safety revert")?;
    let mut ec = Ec::new(backend);
    ec.set_fan_auto()
        .context("failed to revert the fan to BIOS auto")?;
    tracing::info!("fan reverted to BIOS auto control");
    Ok(())
}

/// Forward state and configuration changes as D-Bus signals.
async fn forward_signals(
    connection: zbus::Connection,
    mut state_rx: watch::Receiver<State>,
    mut config_rx: watch::Receiver<String>,
) {
    loop {
        tokio::select! {
            result = state_rx.changed() => {
                if result.is_err() {
                    break;
                }
                let state = state_rx.borrow_and_update().clone();
                if let Err(error) = dbus::emit_state_changed(&connection, state).await {
                    tracing::warn!(%error, "failed to emit StateChanged");
                }
            }
            result = config_rx.changed() => {
                if result.is_err() {
                    break;
                }
                let contents = config_rx.borrow_and_update().clone();
                if let Err(error) = dbus::emit_config_changed(&connection, contents).await {
                    tracing::warn!(%error, "failed to emit ConfigChanged");
                }
            }
        }
    }
}

/// Resolve when the process receives `SIGINT` or `SIGTERM`.
///
/// Signal-handler installation failures are returned as errors so `main`
/// can report them instead of panicking (the shutdown watchdog is the
/// safety net for the EC, per `plans/architecture.md` ADR-007).
async fn shutdown_signal() -> Result<()> {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .context("failed to install the Ctrl+C handler")
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .context("failed to install the SIGTERM handler")?
            .recv()
            .await;
        Ok(())
    };

    #[cfg(not(unix))]
    let terminate: std::future::Future<Output = Result<()>> = std::future::pending();

    tokio::select! {
        result = ctrl_c => result,
        result = terminate => result,
    }
}
