// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

module iota::ecdsa_r1;

#[allow(unused_const)]
/// Error if the public key cannot be recovered from the signature.
const EFailToRecoverPubKey: u64 = 0;

#[allow(unused_const)]
/// Error if the signature is invalid.
const EInvalidSignature: u64 = 1;

#[allow(unused_const)]
/// Hash function name that are valid for ecrecover and secp256k1_verify.
const KECCAK256: u8 = 0;
#[allow(unused_const)]
const SHA256: u8 = 1;

/// @param signature: A 65-bytes signature in form (r, s, v) that is signed using
/// Secp256r1. Reference implementation on signature generation using RFC6979:
/// https://github.com/MystenLabs/fastcrypto/blob/74aec4886e62122a5b769464c2bea5f803cf8ecc/fastcrypto/src/secp256r1/mod.rs
/// The accepted v values are {0, 1, 2, 3}.
/// @param msg: The message that the signature is signed against, this is raw message without hashing.
/// @param hash: The u8 representing the name of hash function used to hash the message when signing.
///
/// If the signature is valid, return the corresponding recovered Secpk256r1 public
/// key, otherwise throw error. This is similar to ecrecover in Ethereum, can only be
/// applied to Secp256r1 signatures. May fail with `EFailToRecoverPubKey` or `EInvalidSignature`.
public native fun secp256r1_ecrecover(
    signature: &vector<u8>,
    msg: &vector<u8>,
    hash: u8,
): vector<u8>;

/// @param public_key: A candidate secp256r1 public key in SEC1 form: compressed (33 bytes,
/// prefix 0x02 or 0x03) or uncompressed (65 bytes, prefix 0x04).
///
/// Returns true if `public_key` is a valid point on the secp256r1 (P-256) curve in one of these
/// forms. For a compressed key, the x-coordinate (bytes 1–32) must have a corresponding y on the
/// curve; approximately half of all 33-byte inputs with a valid prefix byte fail this check.
/// Returns false otherwise, also for a key in the SEC1 compact encoding (prefix 0x05). Passkey
/// public keys use this same curve.
public native fun secp256r1_validate_pubkey(public_key: &vector<u8>): bool;

/// @param signature: A 64-bytes signature in form (r, s) that is signed using
/// Secp256r1. This is an non-recoverable signature without recovery id.
/// Reference implementation on signature generation using RFC6979:
/// https://github.com/MystenLabs/fastcrypto/blob/74aec4886e62122a5b769464c2bea5f803cf8ecc/fastcrypto/src/secp256r1/mod.rs
/// @param public_key: The public key to verify the signature against. The key is a 33-byte SEC1
/// compressed point or a 65-byte SEC1 uncompressed point. A key in the SEC1 compact encoding (first
/// byte 0x05) is rejected and the function returns false.
/// @param msg: The message that the signature is signed against, this is raw message without hashing.
/// @param hash: The u8 representing the name of hash function used to hash the message when signing.
///
/// If the signature is valid to the pubkey and hashed message, return true. Else false.
public native fun secp256r1_verify(
    signature: &vector<u8>,
    public_key: &vector<u8>,
    msg: &vector<u8>,
    hash: u8,
): bool;
