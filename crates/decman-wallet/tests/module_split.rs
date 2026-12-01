//! Pins what moving `flow.rs` into `flow/` must not change: every public item
//! still resolves at its old `decman_wallet::flow::` path. The compile is that
//! check: an item that loses its re-export fails this file with an unresolved
//! import.

/// Every public item that `flow.rs` declared before the split.
#[test]
fn every_flow_item_keeps_its_old_path() {
    #[allow(unused_imports)]
    use decman_wallet::flow::{
        AddedHosts, HostReport, OnboardedParty, WalletHost, add_hosts, execute_co_validated,
        raise_threshold, statuses,
    };
}
