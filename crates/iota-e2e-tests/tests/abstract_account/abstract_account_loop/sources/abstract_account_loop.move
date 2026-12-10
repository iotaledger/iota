// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

/// An authenticator of `AbstractAccount` whose cost depends on the account's
/// key: it aborts at once on a signature of another key, and loops after a
/// signature that checks.
module abstract_account_loop::abstract_account_loop;

use abstract_account::abstract_account::AbstractAccount;
use abstract_account::abstract_account_keyed::borrow_public_key;
use abstract_account::basic_keyed_aa;

/// The loop iterations after a signature that checks. 5,000 iterations bring
/// the authenticator to about 560 computation units: several times a failed
/// signature check, and within the 1,000 units `max_auth_gas` buys at a gas
/// price of 1,000.
const ITERATIONS: u64 = 5_000;

/// Ed25519 signature authenticator that loops `ITERATIONS` times once the
/// signature checks.
#[authenticator]
public fun authenticate_ed25519_then_loop(
    account: &AbstractAccount,
    signature: vector<u8>,
    actx: &AuthContext,
    ctx: &TxContext,
) {
    basic_keyed_aa::authenticate_ed25519(
        &signature,
        borrow_public_key(account),
        actx,
        ctx,
    );
    let mut i = 0;
    while (i < ITERATIONS) {
        i = i + 1;
    };
}
