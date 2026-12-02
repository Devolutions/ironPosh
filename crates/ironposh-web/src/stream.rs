use std::{cell::Cell, convert::TryInto};

use futures::{
    channel::{mpsc::Receiver, oneshot},
    StreamExt,
};
use ironposh_client_core::connector::active_session::UserEvent;
use tracing::{debug, error};
use wasm_bindgen::prelude::*;

use crate::{error::WasmError, WasmPowerShellEvent};

/// The events of one running command.
///
/// Reading is all it does. Stopping the command lives on [`WasmKillSwitch`],
/// a separate object, because wasm-bindgen locks an object for as long as one
/// of its async methods is pending: a `kill()` here would throw "recursive use
/// of an object" whenever the caller is waiting in `next()`.
#[wasm_bindgen]
pub struct WasmPowerShellStream {
    inner: Receiver<UserEvent>,
}

impl WasmPowerShellStream {
    pub(crate) fn new(receiver: Receiver<UserEvent>) -> Self {
        debug!("creating new PowerShell stream");
        Self { inner: receiver }
    }
}

#[wasm_bindgen]
impl WasmPowerShellStream {
    #[wasm_bindgen]
    pub async fn next(&mut self) -> Result<Option<WasmPowerShellEvent>, WasmError> {
        let _next_span =
            tracing::span!(tracing::Level::DEBUG, "WasmPowerShellStream::next").entered();

        debug!("waiting for next PowerShell event");
        let Some(event) = self.inner.next().await else {
            return Ok(None);
        };

        debug!(?event, "received PowerShell event");
        let wasm_powershell_event: WasmPowerShellEvent = (&event).try_into().map_err(|e| {
            error!(?e, "failed to convert PowerShell event");
            e
        })?;
        debug!(
            event_type = ?wasm_powershell_event,
            "converted PowerShell event successfully"
        );

        Ok(Some(wasm_powershell_event))
    }
}

/// Stops one running command.
///
/// Safe to call at any time, including while the command's stream is waiting
/// in `next()`. Only the first call counts: one stop request is all a command
/// can use, so later calls do nothing.
#[wasm_bindgen]
pub struct WasmKillSwitch {
    kill_tx: Cell<Option<oneshot::Sender<()>>>,
}

impl WasmKillSwitch {
    pub(crate) fn new() -> (Self, oneshot::Receiver<()>) {
        let (kill_tx, kill_rx) = oneshot::channel();
        let kill_switch = Self {
            kill_tx: Cell::new(Some(kill_tx)),
        };
        (kill_switch, kill_rx)
    }
}

#[wasm_bindgen]
impl WasmKillSwitch {
    #[wasm_bindgen]
    pub fn kill(&self) {
        let Some(kill_tx) = self.kill_tx.take() else {
            debug!("kill already requested, ignoring");
            return;
        };

        // Sending fails only once the command's task is gone, and then there is
        // nothing left to stop.
        if kill_tx.send(()).is_err() {
            debug!("kill requested after the command ended, ignoring");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_switch_delivers_once_and_ignores_repeats() {
        let (kill_switch, mut kill_rx) = WasmKillSwitch::new();

        kill_switch.kill();
        kill_switch.kill();

        assert_eq!(kill_rx.try_recv(), Ok(Some(())));
    }

    #[test]
    fn kill_after_the_command_ended_is_ignored() {
        let (kill_switch, kill_rx) = WasmKillSwitch::new();

        drop(kill_rx);
        kill_switch.kill();
    }
}
