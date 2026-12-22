//! D-Bus client for the `omafanctrl` daemon.
//!
//! Connection setup and every call are wrapped in a timeout so a hotkey
//! binding can never hang: if the bus is stalled, the daemon is unresponsive,
//! or a polkit prompt is left unanswered, the command fails fast with a clear
//! message instead of blocking the compositor.

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use omafanctrl_core::dbus::{BUS_NAME, INTERFACE_NAME, OBJECT_PATH, State};

/// A client for the daemon's control interface.
pub struct Client {
    proxy: zbus::Proxy<'static>,
    timeout: Duration,
}

impl Client {
    /// Connect to the system bus and resolve the control interface.
    ///
    /// The advertised timeout bounds the *entire* setup, not just the later
    /// method calls: a stalled system bus would otherwise hang before any
    /// timed call. The bus connection and the interface resolution share one
    /// deadline, so connecting cannot exceed `timeout` in total.
    pub async fn connect(timeout: Duration) -> Result<Self> {
        let deadline = tokio::time::Instant::now() + timeout;
        let connection = tokio::time::timeout_at(deadline, zbus::Connection::system())
            .await
            .map_err(|_| anyhow!("timed out connecting to the D-Bus system bus after {timeout:?}"))?
            .context("failed to connect to the D-Bus system bus")?;
        let proxy = tokio::time::timeout_at(
            deadline,
            zbus::Proxy::new(&connection, BUS_NAME, OBJECT_PATH, INTERFACE_NAME),
        )
        .await
        .map_err(|_| anyhow!("timed out resolving the omafanctrl interface after {timeout:?}"))?
        .context("failed to resolve the omafanctrl interface; is omafanctrld running?")?;
        Ok(Self { proxy, timeout })
    }

    /// Fetch the current state.
    pub async fn get_state(&self) -> Result<State> {
        self.call("GetState", &()).await
    }

    /// Set the mode (`bios`, `manual`, or `smart`).
    pub async fn set_mode(&self, mode: &str) -> Result<()> {
        self.call("SetMode", &(mode.to_string(),)).await
    }

    /// Set the manual fan level.
    pub async fn set_manual_level(&self, level: u8) -> Result<()> {
        self.call("SetManualLevel", &(level,)).await
    }

    /// Enable or disable smart-mode hysteresis.
    pub async fn set_hysteresis(&self, enabled: bool) -> Result<()> {
        self.call("SetHysteresis", &(enabled,)).await
    }

    /// Fetch the configuration as `.ini` text.
    pub async fn get_config(&self) -> Result<String> {
        self.call("GetConfig", &()).await
    }

    /// Replace the configuration.
    pub async fn set_config(&self, contents: &str) -> Result<()> {
        self.call("SetConfig", &(contents.to_string(),)).await
    }

    /// Reload the configuration from disk.
    pub async fn reload_config(&self) -> Result<()> {
        self.call("ReloadConfig", &()).await
    }

    /// Call a method with a timeout and a friendly error message.
    async fn call<R, B>(&self, method: &str, body: &B) -> Result<R>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        let future = self.proxy.call(method, body);
        let result = tokio::time::timeout(self.timeout, future)
            .await
            .map_err(|_| anyhow!("timed out after {:?} waiting for the daemon", self.timeout))?;
        result.map_err(|error| anyhow!(describe_error(&error)))
    }
}

/// Turn a zbus error into a message that is useful in a hotkey context.
fn describe_error(error: &zbus::Error) -> String {
    if let zbus::Error::MethodError(name, detail, _) = error {
        return describe_method_error(name.as_str(), detail.as_deref());
    }
    error.to_string()
}

/// Describe a D-Bus method error by its name and optional daemon detail.
fn describe_method_error(name: &str, detail: Option<&str>) -> String {
    if name.contains("NotAuthorized") || name.contains("AccessDenied") {
        "authorization denied: authenticate when prompted, or grant the polkit \
         action org.omarchy.omafanctrl.control"
            .to_string()
    } else {
        match detail {
            Some(detail) if !detail.is_empty() => {
                format!("the daemon rejected the request: {name}: {detail}")
            }
            _ => format!("the daemon rejected the request: {name}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connect_times_out_when_the_bus_is_stalled() {
        // A socket that accepts the connection but never speaks the D-Bus
        // handshake simulates a stalled system bus: without the deadline, the
        // connection setup would hang forever and block the hotkey binding.
        let path = std::env::temp_dir()
            .join(format!("omafanctrl-stalled-bus-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            // Hold every accepted connection open without responding.
            while let Ok((_stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(60));
            }
        });

        // SAFETY: this is the only test in the binary that touches the
        // environment, and it restores (removes) the variable immediately
        // after the awaited call returns.
        unsafe {
            std::env::set_var(
                "DBUS_SYSTEM_BUS_ADDRESS",
                format!("unix:path={}", path.display()),
            );
        }
        let result = Client::connect(Duration::from_millis(250)).await;
        unsafe { std::env::remove_var("DBUS_SYSTEM_BUS_ADDRESS") };
        let _ = std::fs::remove_file(&path);

        let error = match result {
            Ok(_) => panic!("connect must fail with a timeout against a stalled bus"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("timed out connecting to the D-Bus system bus"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn describes_authorization_errors() {
        let message = describe_method_error(
            "org.freedesktop.PolicyKit1.Error.NotAuthorized",
            Some("not authorized"),
        );
        assert!(message.contains("authorization denied"));
        let message = describe_method_error(
            "org.freedesktop.DBus.Error.AccessDenied",
            Some("access denied"),
        );
        assert!(message.contains("authorization denied"));
    }

    #[test]
    fn describes_other_method_errors() {
        let message = describe_method_error("org.omarchy.omafanctrl.Error.UnknownMode", None);
        assert!(message.contains("UnknownMode"));
    }

    #[test]
    fn keeps_daemon_detail_from_method_errors() {
        let message = describe_method_error(
            "org.omarchy.omafanctrl.Error.InvalidConfig",
            Some("Level must be between 0 and 7"),
        );
        assert!(message.contains("Level must be between 0 and 7"));
    }

    #[test]
    fn keeps_daemon_detail_when_translating_a_method_error() {
        let reply = zbus::Message::method_call("/org/omarchy/omafanctrl", "SetConfig")
            .unwrap()
            .build(&())
            .unwrap();
        let error = zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.omarchy.omafanctrl.Error.InvalidConfig")
                .unwrap(),
            Some("Level must be between 0 and 7".to_string()),
            reply,
        );
        let message = describe_error(&error);
        assert!(message.contains("Level must be between 0 and 7"));
    }
}
