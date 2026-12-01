//! Old module paths that the phase-2 split keeps as `pub use` re-exports.
//!
//! The split moved these items into smaller files. Callers outside a split
//! module already pin most old paths, because they would stop compiling.
//! This file pins the rest. Each test reaches its items by the old path, so a
//! lost re-export fails to compile here.

use crate::error::Result;

// Compiling these lines is the whole check for these paths.
#[allow(unused_imports)]
use crate::workflow::external_party::add_hosts::{
    PreparedAddHosts, TENANT_ADD_HOSTS_ARTIFACTS, replication_instance, validate_add_hosts_topology,
};
#[allow(unused_imports)]
use crate::workflow::external_party::steps::HostedExternalPartyHost;
#[allow(unused_imports)]
use crate::workflow::party_replication::acs::record_acs_progress;
#[allow(unused_imports)]
use crate::workflow::proposal_store::SignedProposals;

/// A coordinator publishes a proposal only at the serial after the head, or
/// when the head already is that proposal. Onboarding signs only a proposal
/// that creates its mapping or equals the head.
#[test]
fn topology_proposal_checks_answer_through_the_old_path() -> Result {
    use canton_proto_rs::com::digitalasset::canton::protocol::v30::TopologyTransaction;

    use crate::workflow::topology::{Standing, creates_mapping, proposal_standing};

    // Compiling this line is the whole check for these paths.
    #[allow(unused_imports)]
    use crate::workflow::topology::{
        authorize_while, check_proposal_standing, head_state_query_in,
    };

    // A second `change` at one serial stands for another change that took it.
    let at = |serial, change| TopologyTransaction {
        serial,
        operation: change,
        ..Default::default()
    };

    assert_eq!(proposal_standing("DNS", &at(1, 0), None)?, Standing::Next);
    assert_eq!(
        proposal_standing("DNS", &at(5, 0), Some(&at(4, 0)))?,
        Standing::Next
    );
    assert_eq!(
        proposal_standing("DNS", &at(4, 0), Some(&at(4, 0)))?,
        Standing::InForce
    );
    assert!(proposal_standing("DNS", &at(4, 0), Some(&at(4, 1))).is_err());
    assert!(proposal_standing("DNS", &at(5, 0), Some(&at(6, 0))).is_err());

    creates_mapping("DNS", &at(1, 0), None)?;
    creates_mapping("DNS", &at(1, 0), Some(&at(1, 0)))?;
    assert!(creates_mapping("DNS", &at(2, 0), Some(&at(1, 0))).is_err());
    Ok(())
}
