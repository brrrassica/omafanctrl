//! Background D-Bus client for the GUI.
//!
//! GTK runs its own main loop, so the D-Bus work happens on a dedicated thread
//! with a small Tokio runtime. The thread subscribes to the daemon's
//! `StateChanged` and `ConfigChanged` signals, polls `GetState`/`GetConfig` as a
//! fallback, and forwards updates to the UI over an [`async_channel`]. Commands
//! travel the other way.
//!
//! The GUI may autostart before the daemon (or the system bus itself) is ready,
//! so the connect/subscribe phase is retried every [`RECONNECT_INTERVAL`] until
//! it succeeds instead of killing the worker: the error page recovers on its
//! own as soon as the daemon becomes reachable.

use std::future::Future;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use futures_util::StreamExt;
use omafanctrl_core::dbus::{BUS_NAME, INTERFACE_NAME, OBJECT_PATH, State};

/// A command sent from the UI to the background client.
#[derive(Debug, Clone)]
pub enum Command {
    /// Switch the active mode.
    SetMode(String),
    /// Set the manual fan level.
    SetManualLevel(u8),
    /// Enable or disable smart-mode hysteresis.
    SetHysteresis(bool),
    /// Re-read the configuration from disk.
    ReloadConfig,
    /// Replace the configuration.
    SetConfig(String),
}

/// An update sent from the background client to the UI.
#[derive(Debug, Clone)]
pub enum Update {
    /// A fresh state snapshot.
    State(State),
    /// The current configuration as `.ini` text.
    Config(String),
    /// The daemon could not be reached or returned an error.
    Error(String),
}

/// A handle to the background client.
#[derive(Clone)]
pub struct ClientHandle {
    /// Updates from the daemon.
    pub updates: Receiver<Update>,
    /// Commands to the daemon.
    pub commands: Sender<Command>,
}

impl ClientHandle {
    /// Queue a command, ignoring a closed channel.
    pub fn send(&self, command: Command) {
        let _ = self.commands.try_send(command);
    }
}

/// Delay between reconnection attempts while the daemon or the system bus is
/// not ready yet.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(3);

/// Spawn the background client thread and return a handle to it.
pub fn spawn() -> ClientHandle {
    let (update_tx, update_rx) = async_channel::unbounded();
    let (command_tx, command_rx) = async_channel::unbounded();
    std::thread::Builder::new()
        .name("omafanctrl-dbus".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = update_tx.send_blocking(Update::Error(format!(
                        "failed to start the async runtime: {error}"
                    )));
                    return;
                }
            };
            runtime.block_on(run(update_tx, command_rx));
        })
        .expect("failed to spawn the D-Bus client thread");
    ClientHandle {
        updates: update_rx,
        commands: command_tx,
    }
}

/// Retry `setup` until it succeeds, waiting `interval` between attempts.
///
/// Startup connection failures must not kill the worker (the GUI may start
/// before the daemon or the bus), so the setup is retried indefinitely.
/// `Update::Error` is emitted exactly once — on the first failure — so the
/// error page shows the reason without being spammed while retrying.
async fn retry_until_connected<T, F, Fut>(
    updates: &Sender<Update>,
    interval: Duration,
    mut setup: F,
) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let mut reported_failure = false;
    loop {
        match setup().await {
            Ok(session) => return session,
            Err(error) => {
                if !reported_failure {
                    reported_failure = true;
                    let _ = updates.send(Update::Error(error)).await;
                }
                tokio::time::sleep(interval).await;
            }
        }
    }
}

/// The background event loop.
async fn run(updates: Sender<Update>, commands: Receiver<Command>) {
    // The proxy holds its own connection handle, so the binding itself is
    // unused after setup.
    let (_connection, proxy, mut state_signals, mut config_signals) =
        retry_until_connected(&updates, RECONNECT_INTERVAL, || async {
            let connection = zbus::Connection::system()
                .await
                .map_err(|error| format!("failed to connect to the system bus: {error}"))?;
            let proxy = zbus::Proxy::new(&connection, BUS_NAME, OBJECT_PATH, INTERFACE_NAME)
                .await
                .map_err(|error| format!("the omafanctrl daemon is not available: {error}"))?;
            let state_signals = proxy
                .receive_signal("StateChanged")
                .await
                .map_err(|error| format!("failed to subscribe to StateChanged: {error}"))?;
            let config_signals = proxy
                .receive_signal("ConfigChanged")
                .await
                .map_err(|error| format!("failed to subscribe to ConfigChanged: {error}"))?;
            Ok::<_, String>((connection, proxy, state_signals, config_signals))
        })
        .await;

    refresh_state(&proxy, &updates).await;
    refresh_config(&proxy, &updates).await;

    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                refresh_state(&proxy, &updates).await;
            }
            Some(message) = state_signals.next() => {
                match message.body().deserialize::<State>() {
                    Ok(state) => {
                        let _ = updates.send(Update::State(state)).await;
                    }
                    Err(error) => {
                        let _ = updates
                            .send(Update::Error(format!("malformed StateChanged: {error}")))
                            .await;
                    }
                }
            }
            Some(message) = config_signals.next() => {
                match message.body().deserialize::<String>() {
                    Ok(config) => {
                        let _ = updates.send(Update::Config(config)).await;
                    }
                    Err(error) => {
                        let _ = updates
                            .send(Update::Error(format!("malformed ConfigChanged: {error}")))
                            .await;
                    }
                }
            }
            Ok(command) = commands.recv() => {
                if let Err(error) = apply(&proxy, command).await {
                    let _ = updates.send(Update::Error(error)).await;
                }
                refresh_state(&proxy, &updates).await;
                refresh_config(&proxy, &updates).await;
            }
        }
    }
}

/// Fetch the current state and forward it.
async fn refresh_state(proxy: &zbus::Proxy<'_>, updates: &Sender<Update>) {
    match proxy.call::<_, _, State>("GetState", &()).await {
        Ok(state) => {
            let _ = updates.send(Update::State(state)).await;
        }
        Err(error) => {
            let _ = updates
                .send(Update::Error(format!(
                    "failed to read the daemon state: {error}"
                )))
                .await;
        }
    }
}

/// Fetch the current configuration and forward it.
async fn refresh_config(proxy: &zbus::Proxy<'_>, updates: &Sender<Update>) {
    match proxy.call::<_, _, String>("GetConfig", &()).await {
        Ok(config) => {
            let _ = updates.send(Update::Config(config)).await;
        }
        Err(error) => {
            let _ = updates
                .send(Update::Error(format!(
                    "failed to read the configuration: {error}"
                )))
                .await;
        }
    }
}

/// Apply a command to the daemon.
async fn apply(proxy: &zbus::Proxy<'_>, command: Command) -> Result<(), String> {
    let result = match command {
        Command::SetMode(mode) => proxy.call::<_, _, ()>("SetMode", &(mode,)).await,
        Command::SetManualLevel(level) => proxy.call::<_, _, ()>("SetManualLevel", &(level,)).await,
        Command::SetHysteresis(enabled) => {
            proxy.call::<_, _, ()>("SetHysteresis", &(enabled,)).await
        }
        Command::ReloadConfig => proxy.call::<_, _, ()>("ReloadConfig", &()).await,
        Command::SetConfig(contents) => proxy.call::<_, _, ()>("SetConfig", &(contents,)).await,
    };
    result.map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn retry_reports_the_first_failure_only_and_recovers() {
        let (updates, rx) = async_channel::unbounded();
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();

        // Two failing attempts, then success: the worker must recover instead
        // of dying on the initial failure.
        let session = retry_until_connected(&updates, Duration::from_millis(1), move || {
            let attempt = counter.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt < 2 {
                    Err(format!("attempt {attempt} failed"))
                } else {
                    Ok(attempt)
                }
            }
        })
        .await;

        assert_eq!(session, 2);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        // Exactly one error update, carrying the first failure — the error
        // page must not be spammed while retrying.
        let first = rx.try_recv().unwrap();
        assert!(
            matches!(&first, Update::Error(message) if message.contains("attempt 0 failed")),
            "unexpected update: {first:?}"
        );
        assert!(rx.try_recv().is_err());
    }
}
