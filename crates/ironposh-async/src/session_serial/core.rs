//! Protocol decision core for the serial session loop.
//!
//! Pure synchronous state machine. All queue management, promotion logic, and
//! protocol decisions live here. **No async, no channels** — fully unit-testable.
//!
//! The event loop ([`super::start_serial_session_loop`]) is a thin async shell
//! that shuttles data between I/O channels and this core.

use std::collections::VecDeque;

use anyhow::Context;
use ironposh_client_core::PwshCoreError;
use ironposh_client_core::connector::active_session::{
    ActiveSession, TransportErrorDisposition, UserEvent,
};
use ironposh_client_core::connector::http::HttpResponseTargeted;
use ironposh_client_core::connector::{
    ActiveSessionOutput, UserOperation,
    connection_pool::{ConnectionId, TrySend},
};
use ironposh_client_core::host::{HostCall, HostCallScope};
use ironposh_client_core::runspace_pool::DesiredStream;
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

use super::diag;
use super::scheduler::{DefaultReceiveScheduler, ReceiveScheduler, TargetId};
use crate::HostResponse;
use crate::clock::Instant;

// ── Internal State ─────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct Queues {
    /// Pending HTTP requests (Command, HostResponse, Signal, etc.).
    /// **Always promoted before Receives.**
    work: VecDeque<TrySend>,

    /// Demanded Receive streams — from `SendAndThenReceive`. The server is
    /// expected to have data ready after processing our preceding Send (e.g.,
    /// PSRP key exchange `EncryptedSessionKey`, host-response acknowledgement).
    /// **Always promoted** regardless of pipeline vs runspace-pool.
    demanded_streams: VecDeque<DesiredStream>,

    /// Speculative Receive streams — from `PendingReceive`. Pipeline streams
    /// are promoted; runspace-pool-only streams are **skipped** (would block for
    /// `OperationTimeout` with no useful data). Pipeline Receives already
    /// include runspace pool data, so nothing is lost.
    speculative_streams: Vec<DesiredStream>,

    /// HostCalls waiting to be dispatched to the JS/consumer side.
    host_calls: VecDeque<HostCall>,

    /// User operations buffered while an HTTP request is in flight.
    user_ops: VecDeque<UserOperation>,

    /// User events accumulated during processing, to be drained by the event loop.
    user_events: Vec<UserEvent>,
}

impl Queues {
    fn new(first_receive: TrySend) -> Self {
        let mut work = VecDeque::new();
        work.push_back(first_receive);
        Self {
            work,
            demanded_streams: VecDeque::new(),
            speculative_streams: Vec::new(),
            host_calls: VecDeque::new(),
            user_ops: VecDeque::new(),
            user_events: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostCallState {
    Idle,
    Waiting {
        call_id: i64,
        scope: HostCallScope,
        /// End of the Receive-gating grace window (ms since the loop epoch).
        /// The call stays answerable past this — only the gating stops.
        deadline_ms: u64,
    },
}

/// How long Receive promotion is held back for a dispatched host call. Most
/// answers (auto-replied metadata calls) arrive within milliseconds; a human at
/// Read-Host can take minutes, and holding Receives that long would wedge the
/// session — so past this window we poll again while still awaiting the answer.
const HOST_CALL_GATE_GRACE_MS: u64 = 5_000;

/// Consecutive transport failures on in-flight Receives tolerated before the
/// serial loop gives up. A long-poll Receive is idempotent (re-issuable), so a
/// transient gateway/WS drop should not kill the session — but a dead link must
/// still terminate it.
const MAX_CONSECUTIVE_RECEIVE_TRANSPORT_FAILURES: u32 = 3;

// ── Backend trait ─────────────────────────────────────────────────────────

/// Abstraction over [`ActiveSession`] so that [`SessionCore`] can be tested
/// with a mock backend that doesn't require a real WinRM connection.
pub(super) trait SessionBackend {
    fn accept_client_operation(
        &mut self,
        op: UserOperation,
    ) -> Result<ActiveSessionOutput, PwshCoreError>;

    fn accept_server_response(
        &mut self,
        resp: HttpResponseTargeted,
    ) -> Result<Vec<ActiveSessionOutput>, PwshCoreError>;

    fn fire_receive(
        &mut self,
        streams: Vec<DesiredStream>,
        hold_secs: Option<f64>,
    ) -> Result<TrySend, PwshCoreError>;

    fn handle_transport_error(&mut self, conn_id: ConnectionId) -> TransportErrorDisposition;

    fn active_desired_streams(&self) -> Vec<DesiredStream>;
}

impl SessionBackend for ActiveSession {
    fn accept_client_operation(
        &mut self,
        op: UserOperation,
    ) -> Result<ActiveSessionOutput, PwshCoreError> {
        Self::accept_client_operation(self, op)
    }

    fn accept_server_response(
        &mut self,
        resp: HttpResponseTargeted,
    ) -> Result<Vec<ActiveSessionOutput>, PwshCoreError> {
        Self::accept_server_response(self, resp)
    }

    fn fire_receive(
        &mut self,
        streams: Vec<DesiredStream>,
        hold_secs: Option<f64>,
    ) -> Result<TrySend, PwshCoreError> {
        Self::fire_receive(self, streams, hold_secs)
    }

    fn handle_transport_error(&mut self, conn_id: ConnectionId) -> TransportErrorDisposition {
        Self::handle_transport_error(self, conn_id)
    }

    fn active_desired_streams(&self) -> Vec<DesiredStream> {
        Self::active_desired_streams(self)
    }
}

// ── Send priority ─────────────────────────────────────────────────────────

/// Whether a `SendBack` should be pushed to the front or back of the work queue.
///
/// `Front` is used for user-initiated Signals (Ctrl+C / KillPipeline) so they
/// get maximum priority in the single-connection serial loop.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SendPriority {
    Normal,
    Front,
}

impl SendPriority {
    /// Compute the priority for a user operation — `Front` for KillPipeline,
    /// `Normal` for everything else.
    fn for_user_op(op: &UserOperation) -> Self {
        if matches!(op, UserOperation::KillPipeline { .. }) {
            Self::Front
        } else {
            Self::Normal
        }
    }
}

/// Protocol decision core for the serial session loop.
///
/// Owns all internal queues and the [`ActiveSession`] state machine. Every
/// method is synchronous — the async event loop only needs to call these
/// methods and dispatch the resulting effects.
pub(super) struct SessionCore<S: SessionBackend = ActiveSession> {
    active_session: S,
    epoch: Instant,
    scheduler: DefaultReceiveScheduler,
    next_wakeup_at_ms: Option<u64>,
    in_flight_receive_target: Option<TargetId>,
    queues: Queues,
    host_call_state: HostCallState,
    consecutive_receive_transport_failures: u32,
}

impl SessionCore {
    pub(super) fn new(first_receive: TrySend, active_session: ActiveSession) -> Self {
        Self::new_with_backend(first_receive, active_session)
    }
}

impl<S: SessionBackend> SessionCore<S> {
    fn new_with_backend(first_receive: TrySend, active_session: S) -> Self {
        Self {
            active_session,
            epoch: Instant::now(),
            scheduler: DefaultReceiveScheduler::new(),
            next_wakeup_at_ms: None,
            in_flight_receive_target: None,
            queues: Queues::new(first_receive),
            host_call_state: HostCallState::Idle,
            consecutive_receive_transport_failures: 0,
        }
    }

    pub(super) fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    pub(super) fn next_wakeup_in_ms(&self, now_ms: u64) -> Option<u64> {
        let at = self.next_wakeup_at_ms?;
        Some(at.saturating_sub(now_ms))
    }

    // ── Buffered user ops ─────────────────────────────────────────────────

    /// Drop operations that cannot work in single-connection mode.
    ///
    /// Disconnect/Reconnect require the parallel session loop: the serial loop
    /// keeps exactly one request in flight (usually a long-poll Receive), so a
    /// Disconnect could never be issued concurrently with it. The client API
    /// rejects these up front ([`crate::RemoteAsyncPowershellClient::disconnect`]);
    /// this is defense-in-depth — drop the op instead of terminating the session.
    ///
    /// Returns `true` when the operation was dropped.
    fn drop_unsupported_op(op: &UserOperation) -> bool {
        if matches!(op, UserOperation::Disconnect | UserOperation::Reconnect) {
            warn!(
                target: "serial",
                operation = op.operation_type(),
                "dropping disconnect/reconnect: not supported in serial (single-connection) mode"
            );
            return true;
        }
        false
    }

    /// Process ONE buffered user operation, if the connection is idle
    /// (`work_queue` is empty). Only one per call because
    /// `accept_client_operation` may itself call `send()`, moving the
    /// connection back to Pending.
    pub(super) fn process_one_buffered_op(&mut self) -> anyhow::Result<()> {
        if let Some(op) = self.queues.user_ops.pop_front() {
            diag!("DIAG process buffered: {}", op.operation_type());
            debug!(target: "serial", operation = op.operation_type(), "processing buffered user operation");
            if Self::drop_unsupported_op(&op) {
                return Ok(());
            }
            let priority = SendPriority::for_user_op(&op);
            self.observe_user_op(&op);
            let output = self
                .active_session
                .accept_client_operation(op)
                .context("Failed to accept buffered user operation")?;
            self.route_output(output, priority)?;
        }
        Ok(())
    }

    // ── Promotion ────────────────────────────────────────────────────────

    /// Pick the next HTTP request to send. Returns `None` when idle.
    ///
    /// Promotion priority:
    ///   1. `work_queue` (Send operations)
    ///   2. `demanded_streams` (server will respond — key exchange, etc.)
    ///   3. pipeline streams from `speculative_streams`
    ///   4. runspace-pool-only speculative → skip (returns `None`)
    pub(super) fn promote_next_request(&mut self) -> anyhow::Result<Option<TrySend>> {
        self.next_wakeup_at_ms = None;
        let now_ms = self.now_ms();

        if let Some(req) = self.try_promote_work_queue() {
            return Ok(Some(req));
        }

        // Prefer to hold Receives while a host call awaits its answer — the
        // server blocks them anyway, so polling early just burns round-trips.
        // But the answer can take arbitrarily long (a human at Read-Host) or
        // never come (dropped consumer promise), so after a grace period we
        // resume polling; the session must stay live either way.
        if let Some(gate_until_ms) = self.receive_gate_deadline(now_ms) {
            self.next_wakeup_at_ms = Some(gate_until_ms);
            return Ok(None);
        }

        if let Some(receive) = self.try_promote_demanded_receive(now_ms)? {
            return Ok(Some(receive));
        }

        self.try_promote_speculative_receive(now_ms)
    }

    /// Pop the next item from the work queue (Send operations).
    fn try_promote_work_queue(&mut self) -> Option<TrySend> {
        let req = self.queues.work.pop_front()?;
        diag!(
            "DIAG promote: sending from work_queue ({} remaining)",
            self.queues.work.len()
        );
        trace!(target: "serial", remaining_work = self.queues.work.len(), "promoting work_queue item");
        self.in_flight_receive_target = None;
        Some(req)
    }

    /// Try to promote a demanded Receive (from `SendAndThenReceive`).
    ///
    /// Skips streams that are scheduler-blocked and records wakeup times.
    fn try_promote_demanded_receive(&mut self, now_ms: u64) -> anyhow::Result<Option<TrySend>> {
        while let Some(stream) = self.queues.demanded_streams.pop_front() {
            let target = TargetId::from_stream(&stream);
            if !self.scheduler.is_allowed_target(target, now_ms) {
                if let Some(at) = self.scheduler.next_eligible_at_ms(target) {
                    self.next_wakeup_at_ms =
                        Some(self.next_wakeup_at_ms.map_or(at, |cur| cur.min(at)));
                }
                // Cancelled targets (None) are silently dropped — no wakeup needed.
                continue;
            }

            diag!(
                "DIAG promote: demanded Receive ({} demanded remaining, {} speculative)",
                self.queues.demanded_streams.len(),
                self.queues.speculative_streams.len()
            );
            trace!(
                target: "serial",
                ?stream,
                demanded_remaining = self.queues.demanded_streams.len(),
                speculative_remaining = self.queues.speculative_streams.len(),
                "promoting demanded stream to Receive"
            );
            let hold_secs = self.receive_hold_secs(target, now_ms);
            let receive = self
                .active_session
                .fire_receive(vec![stream], Some(hold_secs))
                .context("Failed to build Receive from demanded stream")?;
            self.in_flight_receive_target = Some(target);
            return Ok(Some(receive));
        }
        Ok(None)
    }

    /// Try to promote a speculative pipeline Receive.
    ///
    /// Skips runspace-pool-only streams (would block for OperationTimeout with
    /// no useful data). Pipeline Receives already include runspace pool data.
    fn try_promote_speculative_receive(&mut self, now_ms: u64) -> anyhow::Result<Option<TrySend>> {
        let mut earliest_blocked: Option<u64> = None;
        let mut idx_to_take: Option<usize> = None;
        for (idx, s) in self.queues.speculative_streams.iter().enumerate() {
            if s.command_id().is_none() {
                continue;
            }
            let target = TargetId::from_stream(s);
            if self.scheduler.is_allowed_target(target, now_ms) {
                idx_to_take = Some(idx);
                break;
            }
            if let Some(at) = self.scheduler.next_eligible_at_ms(target) {
                earliest_blocked = Some(earliest_blocked.map_or(at, |cur| cur.min(at)));
            }
        }

        if let Some(idx) = idx_to_take {
            let stream = self.queues.speculative_streams.remove(idx);
            let target = TargetId::from_stream(&stream);

            diag!(
                "DIAG promote: Receive for pipeline stream ({} speculative remaining)",
                self.queues.speculative_streams.len()
            );
            let hold_secs = self.receive_hold_secs(target, now_ms);
            trace!(
                target: "serial",
                ?stream,
                hold_secs,
                speculative_remaining = self.queues.speculative_streams.len(),
                "promoting pipeline stream to Receive"
            );
            let receive = self
                .active_session
                .fire_receive(vec![stream], Some(hold_secs))
                .context("Failed to build Receive from speculative stream")?;
            self.in_flight_receive_target = Some(target);
            return Ok(Some(receive));
        }

        if let Some(at) = earliest_blocked {
            self.next_wakeup_at_ms = Some(self.next_wakeup_at_ms.map_or(at, |cur| cur.min(at)));
            return Ok(None);
        }

        // Only speculative runspace-pool streams — skip to avoid blocking
        // for OperationTimeout with no useful data.
        if !self.queues.speculative_streams.is_empty() {
            diag!(
                "DIAG promote: skipping speculative runspace-pool-only Receive (would block for OperationTimeout)"
            );
            trace!(target: "serial", "skipping speculative runspace-pool-only Receive, falling through to idle");
        }

        self.in_flight_receive_target = None;
        Ok(None)
    }

    // ── Server response ──────────────────────────────────────────────────

    /// Process an HTTP response from the server.
    pub(super) fn accept_response(&mut self, resp: HttpResponseTargeted) -> anyhow::Result<()> {
        let now_ms = self.now_ms();
        // A response came back — the link is alive; reset the transient-failure tally.
        self.consecutive_receive_transport_failures = 0;
        let in_flight_receive = self.in_flight_receive_target.take();

        let outputs = match self.active_session.accept_server_response(resp) {
            Ok(outputs) => outputs,
            Err(e) => {
                diag!("DIAG ERROR: accept_server_response failed: {:#}", e);
                return Err(e).context("Failed to accept server response");
            }
        };

        let output_types: Vec<&str> = outputs.iter().map(output_type_name).collect();
        diag!("DIAG select: {} outputs: {:?}", outputs.len(), output_types);
        trace!(
            target: "serial",
            output_count = outputs.len(),
            ?output_types,
            "processing server response outputs"
        );

        if let Some(target) = in_flight_receive {
            let timeout_like = outputs.iter().all(|o| {
                matches!(
                    o,
                    ActiveSessionOutput::PendingReceive { .. }
                        | ActiveSessionOutput::OperationSuccess
                        | ActiveSessionOutput::Ignore
                )
            });

            if timeout_like {
                self.scheduler.note_receive_timeout(target, now_ms);
            } else {
                self.scheduler.note_receive_progress(target, now_ms);
            }
        }

        for output in outputs {
            self.route_output(output, SendPriority::Normal)?;
        }
        Ok(())
    }

    // ── Idle processing (connection idle — safe to call accept_client_operation)

    /// Process a user operation when the connection is idle.
    pub(super) fn accept_user_op(&mut self, op: UserOperation) -> anyhow::Result<()> {
        diag!("DIAG idle: user op {}", op.operation_type());
        debug!(
            target: "serial",
            operation = op.operation_type(),
            "user operation received while idle"
        );
        if Self::drop_unsupported_op(&op) {
            return Ok(());
        }
        let priority = SendPriority::for_user_op(&op);
        self.observe_user_op(&op);
        let output = self
            .active_session
            .accept_client_operation(op)
            .context("Failed to accept user operation (idle)")?;
        self.route_output(output, priority)
    }

    /// Process a host-call response when the connection is idle.
    pub(super) fn accept_host_response(&mut self, hr: HostResponse) -> anyhow::Result<()> {
        diag!("DIAG idle: host response received call_id={}", hr.call_id);
        debug!(
            target: "serial",
            call_id = hr.call_id,
            "host-call response received while idle"
        );
        self.scheduler.note_user_activity(self.now_ms());
        if !self.host_response_matches(&hr) {
            warn!(
                target: "serial",
                call_id = hr.call_id,
                "dropping stale host-call response (no matching call outstanding)"
            );
            return Ok(());
        }
        self.host_call_state = HostCallState::Idle;
        let output = self
            .active_session
            .accept_client_operation(UserOperation::SubmitHostResponse {
                call_id: hr.call_id,
                scope: hr.scope,
                submission: hr.submission,
            })
            .context("Failed to submit host response (idle)")?;
        self.route_output(output, SendPriority::Normal)
    }

    // ── Buffering (HTTP in-flight — cannot call accept_client_operation) ─

    /// Buffer a user operation during HTTP in-flight.
    pub(super) fn buffer_user_op(&mut self, op: UserOperation) {
        diag!(
            "DIAG select: buffering user op {} (HTTP in flight)",
            op.operation_type()
        );
        debug!(
            target: "serial",
            operation = op.operation_type(),
            "buffering user operation (HTTP in flight)"
        );
        self.observe_user_op(&op);
        let UserOperation::KillPipeline { pipeline } = &op else {
            self.queues.user_ops.push_back(op);
            return;
        };

        // A kill jumps the queue, but never ahead of the invoke that creates its
        // own pipeline: the kill would find no pipeline and be dropped.
        let pipeline_id = pipeline.id();
        let after_own_invoke = self
            .queues
            .user_ops
            .iter()
            .position(|queued| {
                matches!(queued, UserOperation::InvokeWithSpec { uuid, .. } if *uuid == pipeline_id)
            })
            .map_or(0, |invoke_index| invoke_index + 1);
        self.queues.user_ops.insert(after_own_invoke, op);
    }

    /// Buffer a host-call response during HTTP in-flight.
    ///
    /// Converts to [`UserOperation::SubmitHostResponse`] for later processing,
    /// and marks `host_call_active = false` so the next HostCall can be dispatched.
    pub(super) fn buffer_host_response(&mut self, hr: HostResponse) {
        diag!(
            "DIAG select: buffering host response call_id={} (HTTP in flight)",
            hr.call_id
        );
        debug!(
            target: "serial",
            call_id = hr.call_id,
            "buffering host-call response (HTTP in flight)"
        );
        self.scheduler.note_user_activity(self.now_ms());
        if !self.host_response_matches(&hr) {
            warn!(
                target: "serial",
                call_id = hr.call_id,
                "dropping stale host-call response (no matching call outstanding)"
            );
            return;
        }
        self.queues
            .user_ops
            .push_back(UserOperation::SubmitHostResponse {
                call_id: hr.call_id,
                scope: hr.scope,
                submission: hr.submission,
            });
        self.host_call_state = HostCallState::Idle;
    }

    // ── Effect draining ──────────────────────────────────────────────────

    /// Pop the next HostCall to dispatch, if none is currently active.
    pub(super) fn poll_host_call(&mut self) -> Option<HostCall> {
        if self.is_host_call_active() {
            return None;
        }
        let hc = self.queues.host_calls.pop_front()?;
        diag!(
            "DIAG dispatch: HostCall method={} call_id={} ({} remaining)",
            hc.method_name(),
            hc.call_id(),
            self.queues.host_calls.len()
        );
        info!(
            target: "serial",
            method = %hc.method_name(),
            call_id = hc.call_id(),
            remaining = self.queues.host_calls.len(),
            "dispatching HostCall to consumer"
        );
        self.host_call_state = HostCallState::Waiting {
            call_id: hc.call_id(),
            scope: hc.scope(),
            deadline_ms: self.now_ms() + HOST_CALL_GATE_GRACE_MS,
        };
        Some(hc)
    }

    /// Drain accumulated user events.
    pub(super) fn drain_user_events(&mut self) -> Vec<UserEvent> {
        std::mem::take(&mut self.queues.user_events)
    }

    /// Whether a HostCall is currently active (event loop uses this for `select!` guard).
    pub(super) fn is_host_call_active(&self) -> bool {
        matches!(self.host_call_state, HostCallState::Waiting { .. })
    }

    /// How long Receive promotion should still be held back for host-call
    /// handling, if at all.
    ///
    /// While a dispatched host call is inside its grace window we wait for the
    /// answer (returning the window's end as a wake-up time). Past the window
    /// the call may legitimately still be answered later (slow human input),
    /// but Receives flow again so the session cannot wedge. Undispatched
    /// queued host calls gate only until the loop's next dispatch pass.
    fn receive_gate_deadline(&self, now_ms: u64) -> Option<u64> {
        match &self.host_call_state {
            HostCallState::Waiting { deadline_ms, .. } => {
                (now_ms < *deadline_ms).then_some(*deadline_ms)
            }
            HostCallState::Idle => (!self.queues.host_calls.is_empty()).then_some(now_ms),
        }
    }

    /// A finished (completed/killed) pipeline can no longer consume host-call
    /// responses, and its consumer promise may already be gone (Ctrl+C during
    /// Read-Host). Clearing the waiting state here is what lets the next
    /// pipeline's host calls dispatch instead of queueing behind a corpse.
    fn clear_host_call_for_finished_pipeline(&mut self, pipeline_id: Uuid) {
        let HostCallState::Waiting {
            call_id,
            scope: HostCallScope::Pipeline { command_id },
            ..
        } = &self.host_call_state
        else {
            return;
        };
        if *command_id != pipeline_id {
            return;
        }
        info!(
            target: "serial",
            call_id = *call_id,
            pipeline_id = %pipeline_id,
            "clearing outstanding host call for finished pipeline"
        );
        self.host_call_state = HostCallState::Idle;
    }

    /// Whether this response answers the host call we are actually waiting on.
    /// A stale response (e.g. the consumer rejecting an input promise after the
    /// pipeline was already killed and cleaned up) must be dropped, not
    /// submitted against a dead server-side call.
    fn host_response_matches(&self, hr: &HostResponse) -> bool {
        matches!(
            &self.host_call_state,
            HostCallState::Waiting { call_id, .. } if *call_id == hr.call_id
        )
    }

    /// Whether the request currently in flight is a Receive (vs. a Send).
    pub(super) fn is_in_flight_receive(&self) -> bool {
        self.in_flight_receive_target.is_some()
    }

    /// Tolerate a transport-level failure on the in-flight Receive: a long-poll
    /// Receive is idempotent, so a transient gateway/WS drop is recovered by
    /// re-arming polling instead of tearing down the session. Consults
    /// [`SessionBackend::handle_transport_error`] for its connection bookkeeping,
    /// caps consecutive failures so a dead link still terminates.
    pub(super) fn tolerate_receive_transport_error(
        &mut self,
        conn_id: ConnectionId,
    ) -> anyhow::Result<()> {
        let target = self.in_flight_receive_target.take();
        let disposition = self.active_session.handle_transport_error(conn_id);

        self.consecutive_receive_transport_failures += 1;
        let count = self.consecutive_receive_transport_failures;
        if count > MAX_CONSECUTIVE_RECEIVE_TRANSPORT_FAILURES {
            return Err(anyhow::anyhow!(
                "giving up after {count} consecutive Receive transport failures"
            ));
        }

        warn!(
            target: "serial",
            conn_id = conn_id.inner(),
            ?disposition,
            count,
            "tolerating transport error on in-flight Receive; re-arming polling"
        );

        if let Some(target) = target {
            self.scheduler.note_receive_timeout(target, self.now_ms());
        }
        let streams = self.active_session.active_desired_streams();
        merge_speculative_streams(&mut self.queues.speculative_streams, streams);
        Ok(())
    }

    /// Whether buffered user operations are still waiting to be processed.
    ///
    /// The main loop drains `user_ops` one op per iteration via
    /// [`Self::process_one_buffered_op`]. When a buffered op produces no
    /// promotable HTTP work (e.g. `SubmitHostResponse`), `promote_next_request`
    /// returns `None` and the loop would otherwise block in its idle `select!`,
    /// which only wakes on *external* events. Any remaining buffered op (e.g. a
    /// queued pipeline invoke issued right after a Ctrl+C kill) would then stall
    /// until an unrelated wake-up. The loop consults this to keep iterating
    /// while internal work remains.
    pub(super) fn has_pending_buffered_ops(&self) -> bool {
        !self.queues.user_ops.is_empty()
    }

    // ── Internal routing ─────────────────────────────────────────────────

    /// Route an [`ActiveSessionOutput`] to the appropriate internal queue.
    /// **Never sends HTTP.** Never touches channels.
    ///
    /// `priority` only affects `SendBack`: `Front` pushes to the head of the
    /// work queue (used for KillPipeline signals).
    fn route_output(
        &mut self,
        output: ActiveSessionOutput,
        priority: SendPriority,
    ) -> anyhow::Result<()> {
        match output {
            ActiveSessionOutput::SendBack(reqs) => {
                trace!(target: "serial", request_count = reqs.len(), "enqueue: SendBack → work_queue");
                diag!("DIAG enqueue: SendBack({}) → work_queue", reqs.len());
                if priority == SendPriority::Front {
                    // Preserve order while pushing to the front.
                    for req in reqs.into_iter().rev() {
                        self.queues.work.push_front(req);
                    }
                } else {
                    for req in reqs {
                        self.queues.work.push_back(req);
                    }
                }
            }
            ActiveSessionOutput::SendAndThenReceive {
                send_request,
                then_receive_streams,
            } => {
                // "I just sent something, the server WILL respond."
                // Follow-up streams go to demanded_streams (always promoted).
                trace!(
                    target: "serial",
                    stream_count = then_receive_streams.len(),
                    "enqueue: SendAndThenReceive → work_queue + demanded_streams"
                );
                diag!(
                    "DIAG enqueue: SendAndThenReceive → work_queue + {} demanded streams",
                    then_receive_streams.len()
                );
                self.queues.work.push_back(send_request);
                for s in then_receive_streams {
                    self.queues.demanded_streams.push_back(s);
                }
            }
            ActiveSessionOutput::PendingReceive { desired_streams } => {
                // Speculative: "you should eventually poll these."
                trace!(target: "serial", streams = ?desired_streams, "enqueue: PendingReceive → speculative_streams");
                diag!(
                    "DIAG enqueue: PendingReceive({}) → speculative_streams",
                    desired_streams.len()
                );
                merge_speculative_streams(&mut self.queues.speculative_streams, desired_streams);
            }
            ActiveSessionOutput::HostCall(hc) => {
                diag!(
                    "DIAG enqueue: HostCall method={} call_id={}",
                    hc.method_name(),
                    hc.call_id()
                );
                info!(target: "serial", method = %hc.method_name(), call_id = hc.call_id(), "enqueue: HostCall → pending_host_calls");
                self.queues.host_calls.push_back(hc);
            }
            ActiveSessionOutput::UserEvent(event) => {
                diag!("DIAG enqueue: UserEvent queued");
                trace!(target: "serial", event = ?event, "enqueue: UserEvent → pending_user_events");
                if let UserEvent::PipelineFinished { pipeline } = &event {
                    self.scheduler
                        .note_pipeline_finished(pipeline.id(), self.now_ms());
                    self.clear_host_call_for_finished_pipeline(pipeline.id());
                }
                self.queues.user_events.push(event);
            }
            ActiveSessionOutput::SendBackError(e) => {
                error!(target: "serial", error = %e, "enqueue: SendBackError");
                return Err(anyhow::anyhow!("Session step failed: {e}"));
            }
            ActiveSessionOutput::OperationSuccess => {
                trace!(target: "serial", "enqueue: OperationSuccess (no-op)");
            }
            ActiveSessionOutput::Ignore => {}
        }
        Ok(())
    }

    fn observe_user_op(&mut self, op: &UserOperation) {
        let now_ms = self.now_ms();
        self.scheduler.note_user_activity(now_ms);

        let UserOperation::KillPipeline { pipeline } = op else {
            return;
        };

        let pipeline_id: Uuid = pipeline.id();
        self.scheduler.note_cancel_requested(pipeline_id, now_ms);

        info!(
            target: "serial",
            pipeline_id = %pipeline_id,
            "scheduler: cancel requested"
        );
    }

    /// Server-side hold (Receive OperationTimeout) for the next poll of this
    /// target, in seconds.
    #[allow(clippy::cast_precision_loss)]
    fn receive_hold_secs(&self, target: TargetId, now_ms: u64) -> f64 {
        self.scheduler.receive_hold_ms(target, now_ms) as f64 / 1000.0
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Merge new desired streams into the speculative list, avoiding duplicates.
fn merge_speculative_streams(existing: &mut Vec<DesiredStream>, new_streams: Vec<DesiredStream>) {
    let before = existing.len();
    for s in new_streams {
        if !existing.contains(&s) {
            existing.push(s);
        }
    }
    if existing.len() != before {
        diag!(
            "DIAG merge_speculative: {} → {} streams",
            before,
            existing.len()
        );
    }
}

/// Short name for an [`ActiveSessionOutput`] variant (for diagnostics).
fn output_type_name(o: &ActiveSessionOutput) -> &'static str {
    match o {
        ActiveSessionOutput::SendBack(_) => "SendBack",
        ActiveSessionOutput::SendAndThenReceive { .. } => "SendAndThenReceive",
        ActiveSessionOutput::UserEvent(_) => "UserEvent",
        ActiveSessionOutput::HostCall(_) => "HostCall",
        ActiveSessionOutput::PendingReceive { .. } => "PendingReceive",
        ActiveSessionOutput::OperationSuccess => "OperationSuccess",
        ActiveSessionOutput::Ignore => "Ignore",
        ActiveSessionOutput::SendBackError(_) => "SendBackError",
    }
}

// ── Unit tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use ironposh_client_core::connector::connection_pool::ConnectionId;
    use ironposh_client_core::connector::http::{HttpRequest, Method};
    use ironposh_client_core::host::{HostCallScope, Transport};
    use ironposh_client_core::powershell::PipelineHandle;
    use std::collections::VecDeque;

    // ── Helpers ──────────────────────────────────────────────────────────

    /// Minimal mock backend. Each `SessionBackend` method pops from the
    /// corresponding response queue. Panics if a queue is exhausted.
    struct MockBackend {
        op_responses: VecDeque<ActiveSessionOutput>,
        receive_results: VecDeque<TrySend>,
        transport_error_disposition: TransportErrorDisposition,
        active_streams: Vec<DesiredStream>,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                op_responses: VecDeque::new(),
                receive_results: VecDeque::new(),
                transport_error_disposition: TransportErrorDisposition::Fatal,
                active_streams: Vec::new(),
            }
        }
    }

    impl SessionBackend for MockBackend {
        fn accept_client_operation(
            &mut self,
            _op: UserOperation,
        ) -> Result<ActiveSessionOutput, PwshCoreError> {
            Ok(self
                .op_responses
                .pop_front()
                .expect("MockBackend: op_responses exhausted"))
        }

        fn accept_server_response(
            &mut self,
            _resp: HttpResponseTargeted,
        ) -> Result<Vec<ActiveSessionOutput>, PwshCoreError> {
            Ok(Vec::new())
        }

        fn fire_receive(
            &mut self,
            _streams: Vec<DesiredStream>,
            _hold_secs: Option<f64>,
        ) -> Result<TrySend, PwshCoreError> {
            Ok(self
                .receive_results
                .pop_front()
                .expect("MockBackend: receive_results exhausted"))
        }

        fn handle_transport_error(&mut self, _conn_id: ConnectionId) -> TransportErrorDisposition {
            self.transport_error_disposition
        }

        fn active_desired_streams(&self) -> Vec<DesiredStream> {
            self.active_streams.clone()
        }
    }

    /// Build a dummy `TrySend::JustSend`.
    fn dummy_try_send(conn_id: u32) -> TrySend {
        TrySend::JustSend {
            request: HttpRequest {
                method: Method::Post,
                url: "http://test/wsman".to_string(),
                headers: vec![],
                body: None,
                cookie: None,
            },
            conn_id: ConnectionId::test_new(conn_id),
        }
    }

    /// Create a `SessionCore<S>` with an empty work queue.
    fn core_idle<S: SessionBackend>(mock: S) -> SessionCore<S> {
        let mut core = SessionCore::new_with_backend(dummy_try_send(1), mock);
        // Drain the initial first_receive so the work queue starts empty.
        let _ = core.queues.work.pop_front();
        core
    }

    /// Create a pipeline `DesiredStream` (has a `command_id`).
    fn pipeline_stream(id: Uuid) -> DesiredStream {
        DesiredStream::test_new("stdout", Some(id))
    }

    /// Create a runspace-pool `DesiredStream` (no `command_id`).
    fn runspace_stream() -> DesiredStream {
        DesiredStream::test_new("stdout", None)
    }

    /// Build a minimal `HostCall` for testing (GetName, simplest variant).
    fn dummy_host_call(call_id: i64) -> HostCall {
        HostCall::GetName {
            transport: Transport::new(HostCallScope::RunspacePool, call_id, ()),
        }
    }

    /// Build a `PipelineHandle` for testing.
    fn pipeline_handle(id: Uuid) -> PipelineHandle {
        PipelineHandle::new(id)
    }

    /// Build a `Waiting` host-call state for testing.
    fn waiting(call_id: i64, scope: HostCallScope, deadline_ms: u64) -> HostCallState {
        HostCallState::Waiting {
            call_id,
            scope,
            deadline_ms,
        }
    }

    // ── Promotion priority (6 tests) ────────────────────────────────────

    #[test]
    fn work_queue_items_promoted_before_receives() {
        let mut mock = MockBackend::new();
        mock.receive_results.push_back(dummy_try_send(10));

        let mut core = SessionCore::new_with_backend(dummy_try_send(1), mock);
        // work_queue has the initial first_receive. Add a demanded stream too.
        let id = Uuid::new_v4();
        core.queues.demanded_streams.push_back(pipeline_stream(id));

        let promoted = core.promote_next_request().unwrap();
        assert!(promoted.is_some(), "should promote from work_queue");
        assert_eq!(promoted.unwrap().get_connection_id().inner(), 1);
    }

    #[test]
    fn demanded_streams_promoted_before_speculative() {
        let mut mock = MockBackend::new();
        // fire_receive will be called for the demanded stream.
        mock.receive_results.push_back(dummy_try_send(20));

        let mut core = core_idle(mock);
        let id = Uuid::new_v4();
        core.queues.demanded_streams.push_back(pipeline_stream(id));
        core.queues
            .speculative_streams
            .push(pipeline_stream(Uuid::new_v4()));

        let promoted = core.promote_next_request().unwrap();
        assert!(promoted.is_some());
        assert_eq!(promoted.unwrap().get_connection_id().inner(), 20);
        // The speculative stream should still be there.
        assert_eq!(core.queues.speculative_streams.len(), 1);
    }

    #[test]
    fn speculative_runspace_pool_only_returns_none() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        // Only runspace-pool streams (no command_id) → should skip.
        core.queues.speculative_streams.push(runspace_stream());

        let promoted = core.promote_next_request().unwrap();
        assert!(promoted.is_none());
    }

    #[test]
    fn speculative_pipeline_stream_promoted() {
        let mut mock = MockBackend::new();
        mock.receive_results.push_back(dummy_try_send(30));

        let mut core = core_idle(mock);
        let id = Uuid::new_v4();
        core.queues.speculative_streams.push(pipeline_stream(id));

        let promoted = core.promote_next_request().unwrap();
        assert!(promoted.is_some());
        assert_eq!(promoted.unwrap().get_connection_id().inner(), 30);
    }

    #[test]
    fn host_call_active_blocks_receive_promotion() {
        let mut mock = MockBackend::new();
        mock.receive_results.push_back(dummy_try_send(40));

        let mut core = core_idle(mock);
        core.queues
            .demanded_streams
            .push_back(pipeline_stream(Uuid::new_v4()));
        core.host_call_state = waiting(1, HostCallScope::RunspacePool, u64::MAX);

        let promoted = core.promote_next_request().unwrap();
        assert!(promoted.is_none());
    }

    #[test]
    fn pending_host_calls_block_receive_promotion() {
        let mut mock = MockBackend::new();
        mock.receive_results.push_back(dummy_try_send(50));

        let mut core = core_idle(mock);
        core.queues
            .demanded_streams
            .push_back(pipeline_stream(Uuid::new_v4()));
        core.queues.host_calls.push_back(dummy_host_call(1));

        let promoted = core.promote_next_request().unwrap();
        assert!(promoted.is_none());
    }

    // ── Routing (7 tests) ───────────────────────────────────────────────

    #[test]
    fn route_send_back_normal_appends() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        // Pre-populate work_queue so we can verify append.
        core.queues.work.push_back(dummy_try_send(1));

        let output = ActiveSessionOutput::SendBack(vec![dummy_try_send(2)]);
        core.route_output(output, SendPriority::Normal).unwrap();

        assert_eq!(core.queues.work.len(), 2);
        // First item should still be conn_id=1.
        assert_eq!(core.queues.work[0].get_connection_id().inner(), 1);
        assert_eq!(core.queues.work[1].get_connection_id().inner(), 2);
    }

    #[test]
    fn route_send_back_front_prepends() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        core.queues.work.push_back(dummy_try_send(1));

        let output = ActiveSessionOutput::SendBack(vec![dummy_try_send(2)]);
        core.route_output(output, SendPriority::Front).unwrap();

        assert_eq!(core.queues.work.len(), 2);
        // Front-priority item should be first.
        assert_eq!(core.queues.work[0].get_connection_id().inner(), 2);
        assert_eq!(core.queues.work[1].get_connection_id().inner(), 1);
    }

    #[test]
    fn route_send_and_then_receive_populates_both_queues() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        let id = Uuid::new_v4();

        let output = ActiveSessionOutput::SendAndThenReceive {
            send_request: dummy_try_send(3),
            then_receive_streams: vec![pipeline_stream(id)],
        };
        core.route_output(output, SendPriority::Normal).unwrap();

        assert_eq!(core.queues.work.len(), 1);
        assert_eq!(core.queues.demanded_streams.len(), 1);
    }

    #[test]
    fn route_pending_receive_deduplicates() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        let id = Uuid::new_v4();
        let stream = pipeline_stream(id);

        // Add the same stream twice via PendingReceive.
        core.route_output(
            ActiveSessionOutput::PendingReceive {
                desired_streams: vec![stream.clone()],
            },
            SendPriority::Normal,
        )
        .unwrap();
        core.route_output(
            ActiveSessionOutput::PendingReceive {
                desired_streams: vec![stream],
            },
            SendPriority::Normal,
        )
        .unwrap();

        assert_eq!(
            core.queues.speculative_streams.len(),
            1,
            "streams should be deduplicated"
        );
    }

    #[test]
    fn route_user_event_pipeline_finished_notifies_scheduler() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        let id = Uuid::new_v4();

        let event = UserEvent::PipelineFinished {
            pipeline: pipeline_handle(id),
        };
        core.route_output(ActiveSessionOutput::UserEvent(event), SendPriority::Normal)
            .unwrap();

        // After PipelineFinished, the scheduler should block the pipeline target.
        let target = TargetId::Pipeline(id);
        assert!(
            !core.scheduler.is_allowed_target(target, core.now_ms()),
            "scheduler should block finished pipeline"
        );
    }

    #[test]
    fn route_send_back_error_returns_err() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);

        let output = ActiveSessionOutput::SendBackError(PwshCoreError::InternalError(
            "test error".to_string(),
        ));
        let result = core.route_output(output, SendPriority::Normal);
        assert!(result.is_err());
    }

    #[test]
    fn route_host_call_queued() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);

        let hc = dummy_host_call(42);
        core.route_output(ActiveSessionOutput::HostCall(hc), SendPriority::Normal)
            .unwrap();

        assert_eq!(core.queues.host_calls.len(), 1);
        assert_eq!(core.queues.host_calls[0].call_id(), 42);
    }

    // ── Host-call state (3 tests) ───────────────────────────────────────

    #[test]
    fn poll_host_call_returns_none_when_active() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        core.queues.host_calls.push_back(dummy_host_call(1));
        core.host_call_state = waiting(1, HostCallScope::RunspacePool, u64::MAX);

        assert!(core.poll_host_call().is_none());
    }

    #[test]
    fn poll_host_call_sets_active_flag() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        core.queues.host_calls.push_back(dummy_host_call(1));

        assert!(!core.is_host_call_active());
        let hc = core.poll_host_call();
        assert!(hc.is_some());
        assert!(core.is_host_call_active());
    }

    #[test]
    fn buffer_host_response_clears_active_flag() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        core.host_call_state = waiting(1, HostCallScope::RunspacePool, u64::MAX);

        core.buffer_host_response(HostResponse {
            call_id: 1,
            scope: HostCallScope::RunspacePool,
            submission: ironposh_client_core::host::Submission::NoSend,
        });

        assert!(!core.is_host_call_active());
        // Should have buffered a SubmitHostResponse op.
        assert_eq!(core.queues.user_ops.len(), 1);
    }

    // ── Buffering & processing (4 tests) ────────────────────────────────

    #[test]
    fn buffer_kill_pipeline_goes_to_front() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();

        // Buffer a normal op first.
        core.buffer_user_op(UserOperation::InvokeWithSpec {
            uuid: id1,
            spec: ironposh_client_core::pipeline::PipelineSpec {
                commands: vec![ironposh_client_core::pipeline::PipelineCommand::new_script(
                    "test".to_string(),
                )],
            },
        });

        // Buffer a KillPipeline — should go to front.
        core.buffer_user_op(UserOperation::KillPipeline {
            pipeline: pipeline_handle(id2),
        });

        assert!(matches!(
            core.queues.user_ops.front(),
            Some(UserOperation::KillPipeline { .. })
        ));
    }

    /// A kill switch exists before the pipeline does, so a kill can be buffered
    /// together with its own invoke. It must run after that invoke.
    #[test]
    fn buffer_kill_pipeline_stays_behind_its_own_invoke() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        let other = Uuid::new_v4();
        let own = Uuid::new_v4();
        let invoke = |uuid| UserOperation::InvokeWithSpec {
            uuid,
            spec: ironposh_client_core::pipeline::PipelineSpec {
                commands: vec![ironposh_client_core::pipeline::PipelineCommand::new_script(
                    "test".to_string(),
                )],
            },
        };

        core.buffer_user_op(invoke(other));
        core.buffer_user_op(invoke(own));
        core.buffer_user_op(invoke(Uuid::new_v4()));
        core.buffer_user_op(UserOperation::KillPipeline {
            pipeline: pipeline_handle(own),
        });

        let order: Vec<&str> = core
            .queues
            .user_ops
            .iter()
            .map(UserOperation::operation_type)
            .collect();
        assert_eq!(
            order,
            [
                "InvokeWithSpec",
                "InvokeWithSpec",
                "KillPipeline",
                "InvokeWithSpec"
            ]
        );
        assert!(matches!(
            &core.queues.user_ops[1],
            UserOperation::InvokeWithSpec { uuid, .. } if *uuid == own
        ));
    }

    #[test]
    fn process_buffered_op_allows_kill_even_with_work_queue() {
        let mut mock = MockBackend::new();
        // KillPipeline produces SendBack.
        mock.op_responses
            .push_back(ActiveSessionOutput::SendBack(vec![dummy_try_send(99)]));

        let mut core = SessionCore::new_with_backend(dummy_try_send(1), mock);
        let id = Uuid::new_v4();
        core.queues.user_ops.push_back(UserOperation::KillPipeline {
            pipeline: pipeline_handle(id),
        });

        core.process_one_buffered_op().unwrap();
        assert_eq!(core.queues.user_ops.len(), 0);
        // And the SendBack from KillPipeline should be at the FRONT (priority=Front).
        assert_eq!(core.queues.work[0].get_connection_id().inner(), 99);
    }

    /// Regression: when a buffered op produces no promotable HTTP work but
    /// another buffered op remains, the loop must keep iterating instead of
    /// blocking in its idle `select!`. Reproduces the serial Ctrl+C wedge where
    /// a `SubmitHostResponse` (no work) was processed ahead of the queued prompt
    /// `InvokeWithSpec`, and the loop slept on external events while the invoke
    /// sat unprocessed — hanging the REPL.
    #[test]
    fn pending_buffered_op_keeps_loop_from_idling() {
        let mut mock = MockBackend::new();
        // SubmitHostResponse yields no work; the InvokeWithSpec is never reached
        // in this test (we only process one op, like the loop does per iteration).
        mock.op_responses.push_back(ActiveSessionOutput::Ignore);

        let mut core = core_idle(mock);
        // Order mirrors the live wedge: a host response ahead of the queued invoke.
        core.queues
            .user_ops
            .push_back(UserOperation::SubmitHostResponse {
                call_id: 1,
                scope: HostCallScope::RunspacePool,
                submission: ironposh_client_core::host::Submission::NoSend,
            });
        core.queues
            .user_ops
            .push_back(UserOperation::InvokeWithSpec {
                uuid: Uuid::new_v4(),
                spec: ironposh_client_core::pipeline::PipelineSpec {
                    commands: vec![ironposh_client_core::pipeline::PipelineCommand::new_script(
                        "prompt".to_string(),
                    )],
                },
            });

        // Process one buffered op (the SubmitHostResponse), as the loop does.
        core.process_one_buffered_op().unwrap();

        // No HTTP work was produced...
        assert!(
            core.promote_next_request().unwrap().is_none(),
            "SubmitHostResponse should not promote any HTTP request"
        );
        // ...but the queued invoke is still pending, so the loop must NOT idle.
        assert!(
            core.has_pending_buffered_ops(),
            "buffered InvokeWithSpec must keep the loop iterating, not blocking on external events"
        );
    }

    #[test]
    fn drain_user_events_empties_buffer() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        let id = Uuid::new_v4();

        core.queues.user_events.push(UserEvent::PipelineCreated {
            pipeline: pipeline_handle(id),
        });

        let events = core.drain_user_events();
        assert_eq!(events.len(), 1);

        let events2 = core.drain_user_events();
        assert_eq!(events2.len(), 0);
    }

    // ── Unsupported ops in serial mode (2 tests) ────────────────────────

    #[test]
    fn disconnect_reconnect_dropped_when_idle() {
        // MockBackend panics if the op reaches the backend (op_responses empty),
        // so this also proves the ops never hit ActiveSession.
        let mock = MockBackend::new();
        let mut core = core_idle(mock);

        core.accept_user_op(UserOperation::Disconnect)
            .expect("Disconnect must be dropped, not terminate the serial loop");
        core.accept_user_op(UserOperation::Reconnect)
            .expect("Reconnect must be dropped, not terminate the serial loop");

        assert!(
            core.queues.work.is_empty(),
            "dropped ops must not enqueue work"
        );
    }

    #[test]
    fn disconnect_dropped_when_buffered() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);

        core.buffer_user_op(UserOperation::Disconnect);
        core.process_one_buffered_op()
            .expect("buffered Disconnect must be dropped, not terminate the serial loop");

        assert!(core.queues.user_ops.is_empty());
        assert!(core.queues.work.is_empty());
    }

    // ── Scheduler integration (2 tests) ─────────────────────────────────

    #[test]
    fn scheduler_finished_demanded_is_dropped_without_wakeup() {
        let mut mock = MockBackend::new();
        mock.receive_results.push_back(dummy_try_send(60));

        let mut core = core_idle(mock);
        let id = Uuid::new_v4();
        // Finished targets are permanently dropped, no wakeup.
        core.scheduler.note_pipeline_finished(id, 0);
        core.queues.demanded_streams.push_back(pipeline_stream(id));

        let promoted = core.promote_next_request().unwrap();
        assert!(promoted.is_none());
        // Finished targets should NOT set a wakeup (they are permanently dropped).
        assert!(
            core.next_wakeup_at_ms.is_none(),
            "finished stream should not schedule a wakeup"
        );
    }

    #[test]
    fn empty_polled_demanded_still_promoted_without_wakeup() {
        let mut mock = MockBackend::new();
        mock.receive_results.push_back(dummy_try_send(60));

        let mut core = core_idle(mock);
        let id = Uuid::new_v4();
        let target = TargetId::Pipeline(id);
        // Empty polls only grow the server-side hold; they never park the loop
        // on a client-side sleep, so the target stays eligible for promotion.
        core.scheduler.note_receive_timeout(target, 0);
        core.scheduler.note_receive_timeout(target, 0);
        core.queues.demanded_streams.push_back(pipeline_stream(id));

        let promoted = core.promote_next_request().unwrap();
        assert!(
            promoted.is_some(),
            "empty-polled target must still be polled"
        );
        assert!(
            core.next_wakeup_at_ms.is_none(),
            "adaptive hold must not schedule a client-side wakeup"
        );
        // The grown hold is what parks the Receive server-side.
        assert_eq!(core.scheduler.receive_hold_ms(target, core.now_ms()), 1_000);
    }

    #[test]
    fn accept_response_timeout_grows_receive_hold() {
        // Timeout-like responses grow the server-side hold (no client backoff).
        // We need accept_server_response, so we use a specialized mock.
        struct TimeoutMock;
        impl SessionBackend for TimeoutMock {
            fn accept_client_operation(
                &mut self,
                _op: UserOperation,
            ) -> Result<ActiveSessionOutput, PwshCoreError> {
                unimplemented!()
            }
            fn accept_server_response(
                &mut self,
                _resp: HttpResponseTargeted,
            ) -> Result<Vec<ActiveSessionOutput>, PwshCoreError> {
                // Return timeout-like outputs.
                Ok(vec![ActiveSessionOutput::PendingReceive {
                    desired_streams: vec![DesiredStream::test_new("stdout", Some(Uuid::new_v4()))],
                }])
            }
            fn fire_receive(
                &mut self,
                _streams: Vec<DesiredStream>,
                _hold_secs: Option<f64>,
            ) -> Result<TrySend, PwshCoreError> {
                Ok(dummy_try_send(70))
            }
            fn handle_transport_error(
                &mut self,
                _conn_id: ConnectionId,
            ) -> TransportErrorDisposition {
                TransportErrorDisposition::Fatal
            }
            fn active_desired_streams(&self) -> Vec<DesiredStream> {
                Vec::new()
            }
        }

        let mut core = core_idle(TimeoutMock);
        let pipeline_id = Uuid::new_v4();
        let target = TargetId::Pipeline(pipeline_id);

        // Simulate an in-flight Receive for this target.
        core.in_flight_receive_target = Some(target);
        let hold_before = core.scheduler.receive_hold_ms(target, core.now_ms());

        // Build a minimal HttpResponseTargeted to pass to accept_response.
        // We need ConnectionId and HttpResponse. Using test_new for ConnectionId.
        let resp = HttpResponseTargeted::new(
            ironposh_client_core::connector::http::HttpResponse {
                status_code: 200,
                headers: vec![],
                body: ironposh_client_core::connector::http::HttpBody::Xml(String::new()),
                peer_cert_der: None,
            },
            ConnectionId::test_new(1),
            None,
        );
        core.accept_response(resp).unwrap();

        // A timeout-like response grows the server-side hold, and the target
        // stays eligible (no client-side blocking).
        assert!(
            core.scheduler.receive_hold_ms(target, core.now_ms()) > hold_before,
            "timeout-like response should grow the receive hold"
        );
        assert!(
            core.scheduler.is_allowed_target(target, core.now_ms()),
            "target must remain eligible after an empty poll"
        );
    }

    // ── Host-call gate (4 tests) ────────────────────────────────────────

    /// Within the grace window a pending host call gates Receives (and sets a
    /// wake-up); past it, the same waiting call no longer blocks promotion, so
    /// a slow-to-answer (or never-answering) consumer cannot wedge the session.
    #[test]
    fn host_call_gate_expires_and_promotion_resumes() {
        let mut mock = MockBackend::new();
        mock.receive_results.push_back(dummy_try_send(20));

        let mut core = core_idle(mock);
        core.queues
            .demanded_streams
            .push_back(pipeline_stream(Uuid::new_v4()));

        // Deadline far in the future → gated, with a wake-up at the deadline.
        core.host_call_state = waiting(7, HostCallScope::RunspacePool, u64::MAX);
        assert!(core.promote_next_request().unwrap().is_none());
        assert_eq!(core.next_wakeup_at_ms, Some(u64::MAX));

        // Deadline already elapsed → the Receive promotes while still Waiting.
        core.host_call_state = waiting(7, HostCallScope::RunspacePool, 0);
        let promoted = core.promote_next_request().unwrap().unwrap();
        assert_eq!(promoted.get_connection_id().inner(), 20);
        assert!(
            core.is_host_call_active(),
            "the call must remain answerable after the gate expires"
        );
    }

    /// A response for a call we are no longer waiting on (e.g. the consumer
    /// rejecting an input promise after the pipeline was killed) is dropped,
    /// never submitted. MockBackend panics on submit, so reaching the backend
    /// would fail this test.
    #[test]
    fn stale_host_response_is_dropped() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        core.host_call_state = waiting(7, HostCallScope::RunspacePool, 0);

        core.accept_host_response(HostResponse {
            call_id: 9,
            scope: HostCallScope::RunspacePool,
            submission: ironposh_client_core::host::Submission::NoSend,
        })
        .unwrap();
        assert!(
            core.is_host_call_active(),
            "a mismatched response must not clear the waiting call"
        );

        core.buffer_host_response(HostResponse {
            call_id: 9,
            scope: HostCallScope::RunspacePool,
            submission: ironposh_client_core::host::Submission::NoSend,
        });
        assert!(core.is_host_call_active());
        assert!(
            core.queues.user_ops.is_empty(),
            "a stale response must not be buffered for submission"
        );
    }

    /// PipelineFinished clears an outstanding host call scoped to that pipeline
    /// (its consumer promise may be gone after Ctrl+C), letting the next
    /// pipeline's host calls dispatch. Other scopes are untouched.
    #[test]
    fn finished_pipeline_clears_its_outstanding_host_call() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);
        let pipeline_id = Uuid::new_v4();

        // A call scoped to a different pipeline is untouched.
        core.host_call_state = waiting(
            5,
            HostCallScope::Pipeline {
                command_id: Uuid::new_v4(),
            },
            u64::MAX,
        );
        core.route_output(
            ActiveSessionOutput::UserEvent(UserEvent::PipelineFinished {
                pipeline: pipeline_handle(pipeline_id),
            }),
            SendPriority::Normal,
        )
        .unwrap();
        assert!(core.is_host_call_active());

        // A call scoped to the finished pipeline is cleared.
        core.host_call_state = waiting(
            6,
            HostCallScope::Pipeline {
                command_id: pipeline_id,
            },
            u64::MAX,
        );
        core.route_output(
            ActiveSessionOutput::UserEvent(UserEvent::PipelineFinished {
                pipeline: pipeline_handle(pipeline_id),
            }),
            SendPriority::Normal,
        )
        .unwrap();
        assert!(!core.is_host_call_active());
    }

    /// The matching response still clears the waiting state and submits.
    #[test]
    fn matching_host_response_clears_waiting_and_submits() {
        let mut mock = MockBackend::new();
        mock.op_responses.push_back(ActiveSessionOutput::Ignore);
        // The demanded Receive that was gated behind the host call.
        mock.receive_results.push_back(dummy_try_send(20));

        let mut core = core_idle(mock);
        core.queues
            .demanded_streams
            .push_back(pipeline_stream(Uuid::new_v4()));
        core.host_call_state = waiting(7, HostCallScope::RunspacePool, u64::MAX);
        assert!(core.promote_next_request().unwrap().is_none());

        core.accept_host_response(HostResponse {
            call_id: 7,
            scope: HostCallScope::RunspacePool,
            submission: ironposh_client_core::host::Submission::NoSend,
        })
        .unwrap();
        assert!(!core.is_host_call_active());

        // The previously-gated Receive now promotes.
        let second = core.promote_next_request().unwrap().unwrap();
        assert_eq!(second.get_connection_id().inner(), 20);
    }

    // ── Receive transport-error tolerance (2 tests) ─────────────────────

    /// A transient transport drop on an in-flight Receive must not kill the loop:
    /// it re-arms polling from the active streams instead.
    #[test]
    fn tolerated_receive_transport_error_rearms_polling() {
        let mut mock = MockBackend::new();
        // Serial mode never disconnects, so ActiveSession classifies an Opened-state
        // Receive failure as Fatal; the serial loop tolerates it regardless.
        mock.transport_error_disposition = TransportErrorDisposition::Fatal;
        let id = Uuid::new_v4();
        mock.active_streams = vec![pipeline_stream(id)];

        let mut core = core_idle(mock);
        core.in_flight_receive_target = Some(TargetId::Pipeline(id));

        core.tolerate_receive_transport_error(ConnectionId::test_new(1))
            .expect("first transport error must be tolerated");

        assert!(core.in_flight_receive_target.is_none());
        assert_eq!(
            core.queues.speculative_streams.len(),
            1,
            "polling must be re-armed from the active streams"
        );
    }

    #[test]
    fn receive_transport_errors_become_fatal_after_cap() {
        let mock = MockBackend::new();
        let mut core = core_idle(mock);

        for _ in 0..MAX_CONSECUTIVE_RECEIVE_TRANSPORT_FAILURES {
            core.tolerate_receive_transport_error(ConnectionId::test_new(1))
                .expect("failures under the cap are tolerated");
        }
        assert!(
            core.tolerate_receive_transport_error(ConnectionId::test_new(1))
                .is_err(),
            "a dead link must terminate once the cap is exceeded"
        );
    }

    #[test]
    fn successful_response_resets_receive_failure_tally() {
        let mut mock = MockBackend::new();
        mock.transport_error_disposition = TransportErrorDisposition::Fatal;
        let mut core = core_idle(mock);

        core.tolerate_receive_transport_error(ConnectionId::test_new(1))
            .unwrap();
        core.tolerate_receive_transport_error(ConnectionId::test_new(1))
            .unwrap();

        // A good response resets the tally...
        let resp = HttpResponseTargeted::new(
            ironposh_client_core::connector::http::HttpResponse {
                status_code: 200,
                headers: vec![],
                body: ironposh_client_core::connector::http::HttpBody::Xml(String::new()),
                peer_cert_der: None,
            },
            ConnectionId::test_new(1),
            None,
        );
        core.accept_response(resp).unwrap();

        // ...so the cap starts fresh and the next failures are tolerated again.
        for _ in 0..MAX_CONSECUTIVE_RECEIVE_TRANSPORT_FAILURES {
            core.tolerate_receive_transport_error(ConnectionId::test_new(1))
                .expect("tally reset means these are tolerated");
        }
    }
}
