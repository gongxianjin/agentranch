//! Workbench interface. Submitting does not wait for execution; success means only acceptance.

use crate::core::service::{AppSnapshot, CommandResult, LiveOutputEvent, ServiceHandle, SubmitError, UiCommand};
use std::sync::Arc;

/// `Send` lets the single bridge move its owned backend to the owner loop
/// thread; the trait is intentionally not `Sync` because one consumer owns it.
pub trait Backend: Send {
    fn try_submit(&self, command: UiCommand) -> Result<u64, SubmitError>;
    fn drain_updates(&mut self) -> (Vec<LiveOutputEvent>, Vec<CommandResult>);
    /// Reads the latest published snapshot; may wait on the publication lock.
    fn snapshot(&mut self) -> Arc<AppSnapshot>;
    /// Non-blocking stop request. The core keeps draining until it publishes
    /// its stopped snapshot; `disconnect` waits for cleanup.
    fn request_stop(&self) {}
    /// Stop the live project dispatch by project id without waiting for the
    /// blocked command loop. Default: no live dispatch is reachable.
    fn request_cancel(&self, _project_id: &str) -> bool { false }
    fn disconnect(&self);
    /// Whether the UI close flow must wait for the backend to publish a stopped
    /// snapshot before the window may close. The in-process engine owns the core
    /// and stops it, so the UI waits (default `true`). An HTTP client does not
    /// own the daemon (design §8: closing the GUI must not stop it), so it must
    /// close immediately rather than block on a stop that will never come.
    fn waits_for_stop_on_close(&self) -> bool { true }
}

impl Backend for ServiceHandle {
    fn try_submit(&self, command: UiCommand) -> Result<u64, SubmitError> {
        ServiceHandle::try_submit(self, command)
    }

    fn drain_updates(&mut self) -> (Vec<LiveOutputEvent>, Vec<CommandResult>) {
        ServiceHandle::drain_updates(self)
    }

    fn snapshot(&mut self) -> Arc<AppSnapshot> {
        ServiceHandle::snapshot(self)
    }

    fn request_stop(&self) {
        ServiceHandle::stop(self);
    }

    fn request_cancel(&self, project_id: &str) -> bool {
        ServiceHandle::request_cancel(self, project_id)
    }

    fn disconnect(&self) {
        ServiceHandle::disconnect(self);
    }
}
