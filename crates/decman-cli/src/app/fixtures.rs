//! Fixtures shared by the app tests.

use common::canton_id::CantonId;
use common::types::DecentralizedParty;

/// A valid 34-byte (68 hex char) namespace for building realistic Canton ids.
pub const NS: &str = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";

pub fn party(name: &str) -> DecentralizedParty {
    DecentralizedParty {
        party_id: CantonId::parse(&format!("{name}::{NS}")).unwrap(),
        threshold: 1,
        confirmation_threshold: None,
        owners: Vec::new(),
        my_owner_key: None,
        participants: Vec::new(),
        non_hosting_owners: Vec::new(),
        contracts: Vec::new(),
        local_metadata: None,
    }
}
