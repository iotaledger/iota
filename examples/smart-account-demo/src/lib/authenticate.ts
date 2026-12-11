// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The three ways the demo authenticates a transaction: a plain signature, the built-in
//! authenticator of a `SmartAccount`, and the password authenticator of this example.

import { fromBase64 } from '@iota/bcs';
import { bcs } from '@iota/iota-sdk/bcs';
import type { IotaClient, IotaTransactionBlockResponse } from '@iota/iota-sdk/client';
import { SIGNATURE_SCHEME_TO_FLAG } from '@iota/iota-sdk/cryptography';
import type { Ed25519Keypair } from '@iota/iota-sdk/keypairs/ed25519';
import { MoveAuthenticatorBuilder, MoveSigner } from '@iota/iota-sdk/keypairs/move-authenticator';

/** How the sender of a transaction authenticates. */
export type Authentication =
    /** A signature by the key the sender address derives from. */
    | { kind: 'plain'; keypair: Ed25519Keypair }
    /** A `MoveAuthenticator` carrying a signature by the key attached to the account. */
    | { kind: 'builtin'; keypair: Ed25519Keypair; account: string }
    /** A `MoveAuthenticator` carrying the password of the account. */
    | { kind: 'password'; password: string; account: string };

/** The parts of a flag-prefixed Ed25519 signature: flag || signature || public key. */
export interface SimpleSignatureParts {
    flag: number;
    signature: Uint8Array;
    publicKey: Uint8Array;
}

/** What a transaction's signature field holds, taken apart for display. */
export type SignatureAnatomy =
    | ({ kind: 'plain'; bytes: Uint8Array } & SimpleSignatureParts)
    | {
          kind: 'moveAuthenticator';
          /** The whole signature field: flag || BCS(MoveAuthenticator). */
          bytes: Uint8Array;
          flag: number;
          /** The account object the node loads to find the authenticator function. */
          objectToAuthenticate: {
              objectId: string;
              initialSharedVersion: string;
              mutable: boolean;
          };
          /** The arguments the node passes to the authenticator function, after the account. */
          callArgs: Uint8Array[];
          /** For the built-in authenticator: the signature its one argument holds. */
          innerSignature?: SimpleSignatureParts;
          /** For the password authenticator: the password its one argument holds. */
          password?: string;
      };

export interface SignedTransaction {
    bytes: Uint8Array;
    /** The serialized signature, Base64, as the node takes it. */
    signature: string;
    anatomy: SignatureAnatomy;
}

function splitSimpleSignature(bytes: Uint8Array): SimpleSignatureParts {
    // Ed25519: flag (1) || signature (64) || public key (32)
    return {
        flag: bytes[0],
        signature: bytes.slice(1, 65),
        publicKey: bytes.slice(65),
    };
}

/**
 * Takes a serialized signature apart, as a transaction on chain carries it.
 *
 * The argument of a `MoveAuthenticator` is read as a signature when it has the size and flag
 * of an Ed25519 signature, and as a password otherwise: the two authenticators of this demo.
 */
export function inspectSignature(signature: string): SignatureAnatomy {
    const raw = fromBase64(signature);
    if (raw[0] !== SIGNATURE_SCHEME_TO_FLAG.MoveAuthenticator) {
        return { kind: 'plain', bytes: raw, ...splitSimpleSignature(raw) };
    }

    const { V1: authenticator } = bcs.MoveAuthenticator.parse(raw.slice(1));
    const account = authenticator.objectToAuthenticate.Object?.SharedObject;
    if (!account) {
        throw new Error('a SmartAccount is a shared object');
    }
    const callArgs = authenticator.callArgs.map((arg) => {
        if (!arg.Pure) {
            throw new Error('the authenticators of this demo take pure arguments only');
        }
        return fromBase64(arg.Pure.bytes);
    });

    let innerSignature: SimpleSignatureParts | undefined;
    let password: string | undefined;
    if (callArgs.length === 1) {
        // A `vector<u8>` of 97 bytes: one length byte, then flag || signature || public key.
        if (callArgs[0].length === 98 && callArgs[0][0] === 97 && callArgs[0][1] === 0) {
            innerSignature = splitSimpleSignature(callArgs[0].slice(1));
        } else {
            password = bcs.string().parse(callArgs[0]);
        }
    }
    return {
        kind: 'moveAuthenticator',
        bytes: raw,
        flag: raw[0],
        objectToAuthenticate: {
            objectId: account.objectId,
            initialSharedVersion: String(account.initialSharedVersion),
            mutable: account.mutable,
        },
        callArgs,
        innerSignature,
        password,
    };
}

/** Signs `bytes`, the BCS bytes of a transaction, the way `authentication` says. */
export async function signTransaction(
    client: IotaClient,
    bytes: Uint8Array,
    authentication: Authentication,
): Promise<SignedTransaction> {
    if (authentication.kind === 'plain') {
        const { signature } = await authentication.keypair.signTransaction(bytes);
        return { bytes, signature, anatomy: inspectSignature(signature) };
    }

    // The one argument of the authenticator function, after the account itself.
    let argument: Uint8Array;
    if (authentication.kind === 'builtin') {
        // The same signature a plain address would put in the signature field, over the same
        // bytes. Here it is an argument of `builtin_authenticator_v1`, a `vector<u8>`.
        const { signature } = await authentication.keypair.signTransaction(bytes);
        argument = bcs.vector(bcs.u8()).serialize(fromBase64(signature)).toBytes();
    } else {
        argument = bcs.string().serialize(authentication.password).toBytes();
    }

    // The builder reads the account object to learn the version at which it became shared.
    const data = await new MoveAuthenticatorBuilder(authentication.account)
        .addPure(argument)
        .finish(client);
    const signature = await new MoveSigner(data).getSignature();
    return { bytes, signature, anatomy: inspectSignature(signature) };
}

/** The gas a transaction paid, in nanos. */
export interface GasPaid {
    computation: bigint;
    storage: bigint;
    storageRebate: bigint;
    /** computation + storage - rebate: what the gas coin lost. */
    net: bigint;
}

export interface ExecutedTransaction {
    digest: string;
    success: boolean;
    /** The execution error, when the transaction was executed and failed. */
    error?: string;
    gas: GasPaid;
    signed: SignedTransaction;
    response: IotaTransactionBlockResponse;
}

export function gasPaid(response: IotaTransactionBlockResponse): GasPaid {
    const used = response.effects!.gasUsed;
    const computation = BigInt(used.computationCost);
    const storage = BigInt(used.storageCost);
    const storageRebate = BigInt(used.storageRebate);
    return { computation, storage, storageRebate, net: computation + storage - storageRebate };
}

/**
 * Sends a signed transaction and waits until the node's indexes have it.
 *
 * Throws if the node refuses the transaction, for example for a wrong password. Returns with
 * `success: false` if the transaction was executed and failed.
 */
export async function executeSigned(
    client: IotaClient,
    signed: SignedTransaction,
): Promise<ExecutedTransaction> {
    const response = await client.executeTransactionBlock({
        transactionBlock: signed.bytes,
        signature: signed.signature,
        options: {
            showEffects: true,
            showObjectChanges: true,
            showBalanceChanges: true,
            showEvents: true,
            showInput: true,
        },
    });
    await client.waitForTransaction({ digest: response.digest });
    const status = response.effects!.status;
    return {
        digest: response.digest,
        success: status.status === 'success',
        error: status.error,
        gas: gasPaid(response),
        signed,
        response,
    };
}
