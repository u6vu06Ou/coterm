//! Prototype headless remote-terminal daemon with one-time device pairing.
//!
//! The `client` feature adds the desktop SSH/HTTP/WebSocket client without
//! adding those dependencies to the headless daemon binary.

#[cfg(feature = "client")]
pub mod client;
pub mod daemon;
#[cfg(feature = "client")]
pub mod error;
pub mod headless_cli;
#[cfg(feature = "client")]
pub mod machines;
mod mail;
pub mod pairing;
pub mod reverse_ssh;
#[cfg(feature = "client")]
pub mod secret_store;
pub mod ssh;
#[cfg(feature = "client")]
pub mod tunnel;

#[cfg(feature = "client")]
pub use client::{
    AddMachineInput, RemoteEvent, RemoteHub, RemoteMailEvent, RemotePtyStateEvent,
    RemoteTerminalInfo, RemoteTerminalState, TerminalOutputEvent, TerminalStateEvent,
};
#[cfg(feature = "client")]
pub use error::RemoteError;
#[cfg(feature = "client")]
pub use machines::{MachineStore, RemoteMachine, RemoteMachineStatus};
#[cfg(feature = "client")]
pub use secret_store::SecretStore;
#[cfg(feature = "client")]
pub use tunnel::{
    SSH_EXECUTABLE_ENV, TunnelOptions, reconnect_delay, ssh_arguments, validate_ssh_alias,
};

pub use daemon::{
    DaemonConfig, DaemonError, RemoteTerminalInfo as DaemonTerminalInfo, RunningDaemon,
    start_daemon, start_daemon_with_manager,
};
pub use pairing::{
    Clock, DeviceInfo, IssuedDevice, ManualClock, PairingError, PairingOffer, PairingService,
    SystemClock,
};
