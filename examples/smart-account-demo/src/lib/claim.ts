// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The `ClaimAccount` transaction kind, which `@iota/iota-sdk` 1.17 does not have yet.
//!
//! A claim is not a programmable transaction: it is its own transaction kind, with nothing in
//! it but the public key of the address being claimed. The node runs the claim itself, by
//! calling the private Move function `smart_account_builtin_authenticator::claim_account_v1`.

import { bcs } from '@iota/iota-sdk/bcs';
import type { IotaClient } from '@iota/iota-sdk/client';

import type { ObjectRef } from './encoding.js';

const SmartAccountClaim = bcs.struct('SmartAccountClaim', {
    /** Signature scheme flag of the key. */
    publicKeyScheme: bcs.u8(),
    /** The key, without the scheme flag. */
    publicKeyRawBytes: bcs.vector(bcs.u8()),
});

const AccountClaimKind = bcs.enum('AccountClaimKind', {
    SmartAccount: SmartAccountClaim,
});

const ClaimAccountTransaction = bcs.struct('ClaimAccountTransaction', {
    kind: AccountClaimKind,
});

// `ClaimAccount` is the eighth variant of the node's `TransactionKind`. The first seven are
// listed only to give it its variant number; this schema never writes them.
const TransactionKind = bcs.enum('TransactionKind', {
    ProgrammableTransaction: null,
    Genesis: null,
    ConsensusCommitPrologueV1: null,
    AuthenticatorStateUpdateV1Deprecated: null,
    EndOfEpoch: null,
    RandomnessStateUpdate: null,
    TransactionDenyRulesUpdate: null,
    ClaimAccount: ClaimAccountTransaction,
});

const ClaimTransactionData = bcs.enum('TransactionData', {
    V1: bcs.struct('TransactionDataV1', {
        kind: TransactionKind,
        sender: bcs.Address,
        gasData: bcs.GasData,
        expiration: bcs.TransactionExpiration,
    }),
});

export interface ClaimTransactionInput {
    /** The address being claimed. The public key must derive it. */
    sender: string;
    publicKeyScheme: number;
    publicKeyRawBytes: Uint8Array;
    gasCoin: ObjectRef;
    gasPrice: bigint;
    gasBudget: bigint;
}

/** Returns the BCS bytes of a `ClaimAccount` transaction, ready to be signed by the key. */
export function buildClaimTransaction(input: ClaimTransactionInput): Uint8Array {
    return ClaimTransactionData.serialize({
        V1: {
            kind: {
                ClaimAccount: {
                    kind: {
                        SmartAccount: {
                            publicKeyScheme: input.publicKeyScheme,
                            publicKeyRawBytes: input.publicKeyRawBytes,
                        },
                    },
                },
            },
            sender: input.sender,
            gasData: {
                payment: [
                    {
                        objectId: input.gasCoin.objectId,
                        version: input.gasCoin.version,
                        digest: input.gasCoin.digest,
                    },
                ],
                owner: input.sender,
                price: input.gasPrice,
                budget: input.gasBudget,
            },
            expiration: { None: true },
        },
    }).toBytes();
}

/** How the smallest gas budget of a claim is made up. */
export interface ClaimGasBudget {
    computation: bigint;
    storage: bigint;
    total: bigint;
}

/**
 * The smallest gas budget the node accepts for a claim of a key of `publicKeyLength` bytes:
 * a fixed computation bound at the transaction's gas price, plus the storage the account takes.
 * A claim is not simulated, so this is the budget to declare. The transaction pays what it uses.
 */
export async function claimGasBudget(
    client: IotaClient,
    gasPrice: bigint,
    publicKeyLength: number,
): Promise<ClaimGasBudget> {
    const { attributes } = await client.getProtocolConfig();
    const u64 = (name: string) => {
        const value = attributes[name];
        if (!value || !('u64' in value)) {
            throw new Error(`the network does not set ${name}: claims are not enabled`);
        }
        return BigInt(value.u64);
    };
    const computation = u64('claim_account_max_computation_units') * gasPrice;
    const storage =
        (u64('claim_account_storage_bytes_bound') + BigInt(publicKeyLength)) *
        u64('obj_data_cost_refundable') *
        u64('storage_gas_price');
    return { computation, storage, total: computation + storage };
}
