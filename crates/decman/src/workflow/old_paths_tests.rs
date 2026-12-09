//! Old module paths that the phase-2 split keeps as `pub use` re-exports.
//!
//! The split moved these items into smaller files. Callers outside a split
//! module already pin most old paths, because they would stop compiling.
//! This file pins the rest. It imports each item by its old path, so a lost
//! re-export fails to compile here. The tests of each item sit beside its
//! code.

// Compiling these lines is the whole check for these paths.
#[allow(unused_imports)]
use crate::workflow::external_party::add_hosts::{
    PreparedAddHosts, TENANT_ADD_HOSTS_ARTIFACTS, replication_instance, validate_add_hosts_topology,
};
#[allow(unused_imports)]
use crate::workflow::external_party::steps::{HostedExternalPartyHost, PreparedTopology};
#[allow(unused_imports)]
use crate::workflow::party_replication::acs::record_acs_progress;
#[allow(unused_imports)]
use crate::workflow::proposal_store::SignedProposals;
#[allow(unused_imports)]
use crate::workflow::topology::{
    Standing, authorize_while, check_proposal_standing, creates_mapping, head_state_query_in,
    proposal_standing,
};
