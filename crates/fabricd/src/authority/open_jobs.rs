//! The jobs dispatch reads to learn what it takes next: the open ones, so
//! that an answer costs the open work and not the history.

use fabric_core::managed::ManagedState;

use super::{AuthorityError, Holder, job_states};

/// The jobs that can change what dispatch takes next, oldest first. Fair
/// dispatch gets every job: an actor's turn depends on its past grants.
pub(super) fn list(holder: &Holder, fair: bool) -> Result<Vec<ManagedState>, AuthorityError> {
    match holder {
        Holder::Open(journal) if !fair => job_states(journal, journal.jobs_to_dispatch()?),
        _ => super::list(holder),
    }
}
