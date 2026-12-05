//! The close report (ADR-002 section 6).

use std::io;
use std::sync::{Arc, Mutex, PoisonError};

/// What happened when the backend was closed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CloseOutcome {
    /// redb has not closed the backend yet.
    StillOpen,
    /// The file was sealed.
    Sealed,
    /// Nothing asked for a seal: the file was not sealed when opened and sealing on close is
    /// off, or the backend is read-only.
    NotRequested,
    /// redb did not shut down cleanly (the database needs repair), so the file was left
    /// unsealed.
    SkippedUncleanShutdown,
    /// Other redblue-redb handles had the file open, so the file was left unsealed. Seal it
    /// later with [`seal`](crate::seal) once they have closed.
    SkippedOtherHandlesOpen,
    /// Syncing or sealing failed; the file is left unsealed and unchanged.
    Failed {
        /// The kind of the I/O error.
        kind: io::ErrorKind,
        /// What went wrong.
        message: String,
    },
}

/// A handle, returned by each constructor, that tells what closing the backend did. It stays
/// valid after the database is closed or dropped.
#[derive(Debug, Clone)]
pub struct CloseReport {
    state: Arc<Mutex<State>>,
}

#[derive(Debug)]
struct State {
    outcome: CloseOutcome,
    coordinated: bool,
}

impl CloseReport {
    pub(crate) fn new(coordinated: bool) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                outcome: CloseOutcome::StillOpen,
                coordinated,
            })),
        }
    }

    /// The outcome so far: [`CloseOutcome::StillOpen`] until redb closes the backend.
    pub fn outcome(&self) -> CloseOutcome {
        self.state().outcome.clone()
    }

    /// Whether the backend holds the coordination lock (ADR-002 section 7). `false` where
    /// byte-range locks are unavailable: the backend then goes on uncoordinated, as redb does.
    pub fn coordinated(&self) -> bool {
        self.state().coordinated
    }

    pub(crate) fn set_outcome(&self, outcome: CloseOutcome) {
        self.state().outcome = outcome;
    }

    pub(crate) fn set_uncoordinated(&self) {
        self.state().coordinated = false;
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
