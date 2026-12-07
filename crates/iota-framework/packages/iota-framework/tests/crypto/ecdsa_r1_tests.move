// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

#[test_only]
module iota::ecdsa_r1_tests;

use iota::ecdsa_r1;

#[test]
fun test_ecrecover_pubkey() {
    // test case generated against https://github.com/MystenLabs/fastcrypto/blob/285e3f238112703cdfb7eb21e0ea3100e2882e14/fastcrypto/src/tests/secp256r1_recoverable_tests.rs
    let msg = b"Hello, world!";

    // recover with Keccak256
    let sig =
        x"209841acabd0fdf6d25fa0948b2f5c6c74f930eede89c6fce59502218a3134a147535921bf0cdf5d1990f6f0b3dadb8c05069ddc531db057d325857ce198a52900";
    let pubkey_bytes = x"0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a";
    let pubkey = ecdsa_r1::secp256r1_ecrecover(&sig, &msg, 0);
    assert!(pubkey == pubkey_bytes);

    // recover with Sha256
    let sig =
        x"26d84720652d8bc4ddd1986434a10b3b7b69f0e35a17c6a5987e6d1cba69652f4384a342487642df5e44592d304bea0ceb0fae2e347fa3cec5ce1a8144cfbbb200";
    let pubkey = ecdsa_r1::secp256r1_ecrecover(&sig, &msg, 1);
    assert!(pubkey == pubkey_bytes);
}

#[test]
#[expected_failure(abort_code = ecdsa_r1::EInvalidSignature)]
fun test_ecrecover_pubkey_invalid_sig() {
    let msg = b"Hello, world!";
    let sig =
        x"26d84720652d8bc4ddd1986434a10b3b7b69f0e35a17c6a5987e6d1cba69652f4384a342487642df5e44592d304bea0ceb0fae2e347fa3cec5ce1a8144cfbbb2";
    ecdsa_r1::secp256r1_ecrecover(&sig, &msg, 1);
}

#[test]
fun test_secp256r1_verify_fails_with_recoverable_sig() {
    let msg = b"Hello, world!";
    let pk = x"0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a";
    // signature is a 65-byte recoverable one with recovery id 0
    let sig =
        x"209841acabd0fdf6d25fa0948b2f5c6c74f930eede89c6fce59502218a3134a147535921bf0cdf5d1990f6f0b3dadb8c05069ddc531db057d325857ce198a52900";
    let verify = ecdsa_r1::secp256r1_verify(&sig, &pk, &msg, 0);
    assert!(verify == false);

    // signature is a 65-byte recoverable one with recovery id 1
    let sig =
        x"209841acabd0fdf6d25fa0948b2f5c6c74f930eede89c6fce59502218a3134a147535921bf0cdf5d1990f6f0b3dadb8c05069ddc531db057d325857ce198a52901";
    let verify = ecdsa_r1::secp256r1_verify(&sig, &pk, &msg, 0);
    assert!(verify == false);
}

#[test]
fun test_secp256r1_verify_success_with_nonrecoverable_sig() {
    let msg = b"Hello, world!";
    let pk = x"0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a";

    let sig =
        x"209841acabd0fdf6d25fa0948b2f5c6c74f930eede89c6fce59502218a3134a147535921bf0cdf5d1990f6f0b3dadb8c05069ddc531db057d325857ce198a529";
    let verify = ecdsa_r1::secp256r1_verify(&sig, &pk, &msg, 0);
    assert!(verify == true);

    let sig =
        x"26d84720652d8bc4ddd1986434a10b3b7b69f0e35a17c6a5987e6d1cba69652f4384a342487642df5e44592d304bea0ceb0fae2e347fa3cec5ce1a8144cfbbb2";
    let verify = ecdsa_r1::secp256r1_verify(&sig, &pk, &msg, 1);
    assert!(verify == true);
}

// The key above in the SEC1 compact encoding 0x05 || x, which decodes to the same key. Since
// protocol version 42 it is rejected.
#[test]
fun test_secp256r1_verify_rejects_compact_public_key() {
    let msg = b"Hello, world!";
    let pk = x"0527322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a";

    let sig =
        x"209841acabd0fdf6d25fa0948b2f5c6c74f930eede89c6fce59502218a3134a147535921bf0cdf5d1990f6f0b3dadb8c05069ddc531db057d325857ce198a529";
    let verify = ecdsa_r1::secp256r1_verify(&sig, &pk, &msg, 0);
    assert!(verify == false);
}

#[test]
fun test_secp256r1_invalid_public_key_length() {
    let msg = b"Hello, world!";
    let pk = x"0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def576260";

    let sig =
        x"209841acabd0fdf6d25fa0948b2f5c6c74f930eede89c6fce59502218a3134a147535921bf0cdf5d1990f6f0b3dadb8c05069ddc531db057d325857ce198a529";
    let verify = ecdsa_r1::secp256r1_verify(&sig, &pk, &msg, 0);
    assert!(verify == false);
}

#[test]
fun test_secp256r1_validate_pubkey_valid() {
    let pk = x"0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a";
    assert!(ecdsa_r1::secp256r1_validate_pubkey(&pk));
}

#[test]
fun test_secp256r1_validate_pubkey_invalid() {
    // Prefix 0x00 is not a valid compressed-point prefix (must be 0x02 or 0x03).
    assert!(
        !ecdsa_r1::secp256r1_validate_pubkey(
            &x"000000000000000000000000000000000000000000000000000000000000000000",
        ),
    );

    // Prefix 0x01 is also not a valid compressed-point prefix.
    assert!(
        !ecdsa_r1::secp256r1_validate_pubkey(
            &x"010000000000000000000000000000000000000000000000000000000000000000",
        ),
    );

    // Prefix 0x04 is the uncompressed-point prefix; secp256r1_validate_pubkey only
    // accepts the 33-byte compressed form, so a 33-byte 0x04-prefixed input is invalid.
    assert!(
        !ecdsa_r1::secp256r1_validate_pubkey(
            &x"040000000000000000000000000000000000000000000000000000000000000000",
        ),
    );

    // Wrong lengths return false (the function does not abort).
    assert!(!ecdsa_r1::secp256r1_validate_pubkey(&x""));
    // 32 bytes — one byte too short
    assert!(
        !ecdsa_r1::secp256r1_validate_pubkey(
            &x"0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def576260",
        ),
    );
    // 34 bytes — one byte too long
    assert!(
        !ecdsa_r1::secp256r1_validate_pubkey(
            &x"0227322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a00",
        ),
    );
}

#[test]
fun test_secp256r1_validate_pubkey_rejects_compact_keys() {
    // The valid key above in the SEC1 compact encoding 0x05 || x, which decodes to the same key.
    assert!(
        !ecdsa_r1::secp256r1_validate_pubkey(
            &x"0527322b3a891a0a280d6bc1fb2cbb23d28f54906fd6407f5f741f6def5762609a",
        ),
    );
}

#[test]
fun test_secp256r1_validate_pubkey_accepts_uncompressed_keys() {
    // The generator point, compressed and uncompressed (0x04).
    assert!(
        ecdsa_r1::secp256r1_validate_pubkey(
            &x"036b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
        ),
    );
    assert!(
        ecdsa_r1::secp256r1_validate_pubkey(
            &x"046b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c2964fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
        ),
    );
}
