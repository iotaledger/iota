// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

// The public key is in the SEC1 compact encoding (first byte 0x05), and the signature is valid for
// the same key in the compressed encoding. Before protocol version 42 verification succeeds.

//# init --addresses test=0x0 --accounts A --protocol-version 41

//# publish

module test::m;

use iota::ecdsa_r1;

public fun verify() {
    let public_key = x"0527322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a";
    let signature =
        x"209841acabd0fdf6d25fa0948b2f5c6c74f930eede89c6fce59502218a3134a147535921bf0cdf5d1990f6f0b3dadb8c05069ddc531db057d325857ce198a529";
    assert!(ecdsa_r1::secp256r1_verify(&signature, &public_key, &b"Hello, world!", 0));
}

//# run test::m::verify --sender A
