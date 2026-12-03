#!/bin/bash
# Turn on the SV participant's Admin API check on the running localnet and
# restart Canton. The canton_admin_auth phase of the Rust e2e runs this; see
# that phase.
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/env.sh"
enable_localnet_admin_auth
