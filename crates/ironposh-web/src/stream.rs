use std::{cell::Cell, convert::TryInto};

use futures::{
    channel::{mpsc::Receiver, oneshot},
    lock::Mutex,
    StreamExt,
};
use ironposh_client_core::{connector::active_session::UserEvent, powershell::PipelineHandle};
use tracing::{debug, error};
use wasm_bindgen::prelude::*;

use crate::{error::WasmError, WasmPowerShellEvent};

/// Events of one running command, plus the way to stop it.
///
/// Every method takes `&self`. wasm-bindgen keeps the borrow of an async
/// method alive until its promise settles, so with `&mut self` a `kill()`
/// called while `next()` was still waiting threw "recursive use of an object"
/// and a command that printed nothing could not be stopped.
#[wasm_bindgen]
pub struct WasmPowerShellStream {
    inner: Mutex<Receiver<UserEvent>>,
    pipeline_handle: Cell<Option<PipelineHandle>>,
    kill_sender: Cell<Option<oneshot::Sender<PipelineHandle>>>,
}

impl WasmPowerShellStream {
    pub(crate) fn new(
        receiver: Receiver<UserEvent>,
        kill_sender: oneshot::Sender<PipelineHandle>,
    ) -> Self {
        debug!("creating new PowerShell stream");
        Self {
            inner: Mutex::new(receiver),
            pipeline_handle: Cell::new(None),
            kill_sender: Cell::new(Some(kill_sender)),
        }
    }
}

#[wasm_bindgen]
impl WasmPowerShellStream {
    #[wasm_bindgen]
    pub async fn next(&self) -> Result<Option<WasmPowerShellEvent>, WasmError> {
        let _next_span =
            tracing::span!(tracing::Level::DEBUG, "WasmPowerShellStream::next").entered();

        debug!("waiting for next PowerShell event");
        let event = self.inner.lock().await.next().await;

        let result = if let Some(event) = &event {
            debug!(?event, "received PowerShell event");
            let wasm_powershell_event: WasmPowerShellEvent = event.try_into().map_err(|e| {
                error!(?e, "failed to convert PowerShell event");
                e
            })?;
            debug!(
                event_type = ?wasm_powershell_event,
                "converted PowerShell event successfully"
            );

            Ok(Some(wasm_powershell_event))
        } else {
            Ok(None)
        };

        if let Some(UserEvent::PipelineCreated { pipeline }) = event {
            self.pipeline_handle.set(Some(pipeline));
        }

        result
    }

    #[wasm_bindgen]
    pub fn kill(&self) -> Result<(), WasmError> {
        let _kill_span =
            tracing::span!(tracing::Level::INFO, "WasmPowerShellStream::kill").entered();

        let Some(pipeline_handle) = self.pipeline_handle.take() else {
            debug!("no pipeline handle available, cannot send kill signal");
            return Ok(());
        };

        let Some(kill_sender) = self.kill_sender.take() else {
            debug!("kill signal already sent, ignoring");
            return Ok(());
        };

        debug!("killing PowerShell pipeline");

        kill_sender.send(pipeline_handle).map_err(|e| {
            error!(?e, "failed to send kill signal");
            WasmError::Generic("failed to send kill signal".into())
        })?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{channel::mpsc, FutureExt};
    use uuid::Uuid;

    /// Ctrl+C on a command that prints nothing: the consumer is parked in
    /// `next()` and `kill()` must still go through.
    #[test]
    fn kill_goes_through_while_next_is_waiting() {
        let (mut event_tx, event_rx) = mpsc::channel(1);
        let (kill_tx, mut kill_rx) = oneshot::channel();
        let stream = WasmPowerShellStream::new(event_rx, kill_tx);

        let pipeline_id = Uuid::new_v4();
        event_tx
            .try_send(UserEvent::PipelineCreated {
                pipeline: PipelineHandle::new(pipeline_id),
            })
            .expect("channel has room for one event");
        stream
            .next()
            .now_or_never()
            .expect("PipelineCreated is already queued")
            .expect("PipelineCreated converts");

        let mut waiting = Box::pin(stream.next());
        assert!(
            (&mut waiting).now_or_never().is_none(),
            "no event is queued, so next() must still be waiting"
        );

        stream.kill().expect("kill must be accepted");

        let killed = kill_rx
            .try_recv()
            .expect("kill channel is still open")
            .expect("kill must have been sent");
        assert_eq!(killed.id(), pipeline_id);
    }
}
