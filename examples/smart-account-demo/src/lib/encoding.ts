// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The values a client computes by itself for a `SmartAccount`: the hash a public key is
//! indexed under, the nonce of a transaction, and the text of a key proof.

import { fromBase58, toBase58, toHex } from '@iota/bcs';
import { bcs } from '@iota/iota-sdk/bcs';
import type { IotaClient } from '@iota/iota-sdk/client';
import { normalizeIotaAddress } from '@iota/iota-sdk/utils';
import { blake2b } from '@noble/hashes/blake2b';

/** The reference of an object: its ID, version and digest. */
export interface ObjectRef {
    objectId: string;
    version: string | number;
    digest: string;
}

/** Signature scheme flags, as the node and the Move `signature_scheme` module number them. */
export const SCHEME_FLAG = {
    ed25519: 0,
    secp256k1: 1,
    secp256r1: 2,
    multisig: 3,
    passkey: 6,
} as const;

export function blake2b256(bytes: Uint8Array): Uint8Array {
    return blake2b(bytes, { dkLen: 32 });
}

export function concat(...parts: Uint8Array[]): Uint8Array {
    const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let offset = 0;
    for (const part of parts) {
        out.set(part, offset);
        offset += part.length;
    }
    return out;
}

/**
 * The hash a public key is indexed under, Base58 encoded:
 * blake2b256(scheme flag || raw public key bytes).
 *
 * The JSON-RPC and GraphQL lookups take this hash, so a wallet does not send the key itself.
 */
export function keyId(schemeFlag: number, rawPublicKey: Uint8Array): string {
    return toBase58(blake2b256(concat(Uint8Array.of(schemeFlag), rawPublicKey)));
}

/**
 * The nonce of a transaction that pays with `gasCoin` as its first gas coin:
 * blake2b256(0x00 || BCS(object reference)).
 *
 * A coin version is spent by at most one executed transaction, so at most one has this nonce.
 */
export function transactionNonce(gasCoin: ObjectRef): Uint8Array {
    const reference = bcs.IotaObjectRef.serialize({
        objectId: gasCoin.objectId,
        version: gasCoin.version,
        digest: gasCoin.digest,
    }).toBytes();
    // 0x00 is the gas coin source, the only source of a nonce today.
    return blake2b256(concat(Uint8Array.of(0), reference));
}

/** What a key proof names. */
export interface KeyProofFields {
    /** The digest of the genesis checkpoint, 32 bytes. */
    chainIdentifier: Uint8Array;
    /** The account the key is attached to. */
    account: string;
    /** Whether the transaction creates the account. */
    newAccount: boolean;
    /** The nonce of the transaction that attaches the key. */
    nonce: Uint8Array;
    /** The last epoch in which the proof is valid. */
    validUntilEpoch: bigint;
}

/**
 * The text a key holder signs, as an IOTA personal message, to approve attaching their key to
 * a `SmartAccount`. The node writes the same text in
 * `smart_account_builtin_authenticator::verify_key_proof`.
 */
export function keyProofMessage(fields: KeyProofFields): string {
    return [
        'check: 0x2::smart_account_builtin_authenticator::verify_key_proof',
        `network: ${toHex(fields.chainIdentifier)}`,
        // The node writes the address in full, with 64 hex digits.
        `account: ${normalizeIotaAddress(fields.account)}`,
        `new account: ${fields.newAccount}`,
        `nonce: ${toHex(fields.nonce)}`,
        `valid until epoch: ${fields.validUntilEpoch}`,
    ].join('\n');
}

/**
 * The chain identifier a key proof names: the digest of the genesis checkpoint, 32 bytes.
 * `getChainIdentifier` returns only its first 4 bytes, so this reads checkpoint 0, which the
 * node must still serve.
 */
export async function fetchChainIdentifier(client: IotaClient): Promise<Uint8Array> {
    const genesis = await client.getCheckpoint({ id: '0' });
    return fromBase58(genesis.digest);
}
