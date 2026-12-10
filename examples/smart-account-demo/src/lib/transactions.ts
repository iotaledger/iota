// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The transactions of the demo, as programmable transactions built with `@iota/iota-sdk`.

import { fromBase64 } from '@iota/bcs';
import type { IotaClient, IotaTransactionBlockResponse } from '@iota/iota-sdk/client';
import type { Ed25519Keypair } from '@iota/iota-sdk/keypairs/ed25519';
import { Transaction } from '@iota/iota-sdk/transactions';

import { FRAMEWORK, SMART_ACCOUNT_TYPE } from './config.js';
import type { KeyProofFields, ObjectRef } from './encoding.js';
import { blake2b256, fetchChainIdentifier, keyProofMessage, transactionNonce } from './encoding.js';

/** A published password authenticator package. */
export interface Deployment {
    packageId: string;
    /** The `PackageMetadataV1` object of the package, which lists its authenticator functions. */
    metadataId: string;
}

/** A compiled Move package, as `iota move build --dump-bytecode-as-base64` prints it. */
export interface CompiledPackage {
    modules: string[];
    dependencies: string[];
}

export const PASSWORD_MODULE = 'password_authenticator';
export const PASSWORD_FUNCTION = 'authenticate';

/** Sends `amount` nanos from the gas coin of `sender` to `recipient`. */
export function transferTransaction(sender: string, recipient: string, amount: bigint) {
    const tx = new Transaction();
    const [coin] = tx.splitCoins(tx.gas, [amount]);
    tx.transferObjects([coin], recipient);
    tx.setSender(sender);
    return tx;
}

/** A key holder's approval to attach their key to an account, and everything it was made of. */
export interface KeyProof {
    fields: KeyProofFields;
    /** The text that was signed. */
    message: string;
    /** The signature, flag || signature || public key, as the Move function takes it. */
    signature: Uint8Array;
    /** The gas coin the nonce comes from. The transaction must pay with it. */
    gasCoin: ObjectRef;
    /** The balance of the gas coin, in nanos. */
    gasCoinBalance: bigint;
}

/**
 * Makes the proof that the holder of `keypair` approves attaching the key to the existing
 * account `account`, in a transaction that pays with the account's largest coin.
 *
 * The proof names the nonce of the transaction, which comes from its first gas coin. So the
 * gas coin is picked here, before the key holder signs, and the transaction must pay with it.
 */
export async function makeKeyProof(
    client: IotaClient,
    account: string,
    keypair: Ed25519Keypair,
): Promise<KeyProof> {
    const coins = await client.getCoins({ owner: account });
    const coin = coins.data.sort((a, b) => Number(BigInt(b.balance) - BigInt(a.balance)))[0];
    if (!coin) {
        throw new Error('the account has no coin to pay for gas');
    }
    const gasCoin = { objectId: coin.coinObjectId, version: coin.version, digest: coin.digest };

    const { epoch } = await client.getLatestIotaSystemState();
    const fields: KeyProofFields = {
        chainIdentifier: await fetchChainIdentifier(client),
        account,
        newAccount: false,
        nonce: transactionNonce(gasCoin),
        // The proof stays valid through the next epoch, in case this one ends before the
        // transaction is executed.
        validUntilEpoch: BigInt(epoch) + 1n,
    };
    const message = keyProofMessage(fields);
    const { signature } = await keypair.signPersonalMessage(new TextEncoder().encode(message));
    return {
        fields,
        message,
        signature: fromBase64(signature),
        gasCoin,
        gasCoinBalance: BigInt(coin.balance),
    };
}

/**
 * Makes `tx` pay with the gas coin of `proof`, and sets its gas budget from a dry run with
 * that coin.
 *
 * The SDK would set the budget by itself, but it simulates without the gas coins, and the
 * node then runs the simulation with a mock coin. A mock coin gives another nonce, so the
 * key proof would fail there.
 */
async function payWithGasCoinOf(client: IotaClient, tx: Transaction, proof: KeyProof) {
    const gasPrice = await client.getReferenceGasPrice();
    tx.setGasPayment([proof.gasCoin]);
    tx.setGasPrice(gasPrice);
    // For the dry run: as much as the coin can pay, at most 1 IOTA.
    tx.setGasBudget(proof.gasCoinBalance < 1_000_000_000n ? proof.gasCoinBalance : 1_000_000_000n);

    const simulated = await client.dryRunTransactionBlock({
        transactionBlock: await tx.build({ client }),
    });
    const { status, gasUsed } = simulated.effects;
    if (status.status !== 'success') {
        throw new Error(`the transaction would fail: ${status.error}`);
    }
    // The authenticator is not part of the dry run: add the most it may use.
    tx.setGasBudget(
        withMargin(BigInt(gasUsed.computationCost) + BigInt(gasUsed.storageCost)) +
            (await maxAuthGas(client)),
    );
}

/** `max_auth_gas` of the current epoch: the most gas, in nanos, that authentication may use. */
export async function maxAuthGas(client: IotaClient): Promise<bigint> {
    const value = (await client.getProtocolConfig()).attributes.max_auth_gas;
    if (!value || !('u64' in value)) {
        throw new Error('the network does not set max_auth_gas');
    }
    return BigInt(value.u64);
}

/**
 * `simulated` plus a tenth: the state a transaction reads can change between the dry run and
 * the execution, and with it the gas it uses.
 */
function withMargin(simulated: bigint): bigint {
    return simulated + simulated / 10n;
}

/**
 * Sets the gas budget of `tx`, sent by a `SmartAccount`, unless it has one. The SDK estimates a
 * budget from a dry run, which runs no authenticator, so the most that authentication may use
 * is added to that estimate.
 */
export async function setAccountGasBudget(client: IotaClient, tx: Transaction) {
    if (tx.getData().gasData.budget) {
        return;
    }
    await tx.build({ client });
    const estimate = BigInt(tx.getData().gasData.budget ?? 0);
    tx.setGasBudget(estimate + (await maxAuthGas(client)));
}

/** Adds the call that makes a Move `PublicKey` of the key of `keypair`. */
function publicKeyArgument(tx: Transaction, keypair: Ed25519Keypair) {
    return tx.moveCall({
        target: `${FRAMEWORK}::public_key::from_prefixed_bytes`,
        // flag || raw public key
        arguments: [tx.pure.vector('u8', keypair.getPublicKey().toIotaBytes())],
    });
}

/**
 * The transaction in which `account` replaces its key with the key of `newKeypair`.
 * The account sends it, authenticated by its current key; the new key signs only the proof.
 */
export async function rotatePublicKeyTransaction(
    client: IotaClient,
    account: string,
    newKeypair: Ed25519Keypair,
) {
    const proof = await makeKeyProof(client, account, newKeypair);
    const tx = new Transaction();
    tx.moveCall({
        target: `${FRAMEWORK}::smart_account_builtin_authenticator::rotate_public_key`,
        arguments: [
            tx.object(account),
            publicKeyArgument(tx, newKeypair),
            tx.pure.vector('u8', proof.signature),
            tx.pure.u64(proof.fields.validUntilEpoch),
        ],
    });
    tx.setSender(account);
    await payWithGasCoinOf(client, tx, proof);
    return { tx, proof };
}

/** Publishes `compiled` and sends the upgrade capability to `sender`. */
export function publishTransaction(sender: string, compiled: CompiledPackage) {
    const tx = new Transaction();
    const [upgradeCap] = tx.publish({
        modules: compiled.modules,
        dependencies: compiled.dependencies,
    });
    tx.transferObjects([upgradeCap], sender);
    tx.setSender(sender);
    return tx;
}

/** Reads the IDs of the package a publish transaction created. */
export function deploymentOf(response: IotaTransactionBlockResponse): Deployment {
    let packageId: string | undefined;
    let metadataId: string | undefined;
    for (const change of response.objectChanges ?? []) {
        if (change.type === 'published') {
            packageId = change.packageId;
        } else if (
            change.type === 'created' &&
            change.objectType.endsWith('::package_metadata::PackageMetadataV1')
        ) {
            metadataId = change.objectId;
        }
    }
    if (!packageId || !metadataId) {
        throw new Error('the transaction did not publish a package');
    }
    return { packageId, metadataId };
}

/** The Blake2b-256 hash of a password, as the password authenticator stores it. */
export function passwordHash(password: string): Uint8Array {
    return blake2b256(new TextEncoder().encode(password));
}

/**
 * The transaction in which `account` switches from the built-in authenticator to the password
 * authenticator of `deployment`. It stores the hash of `password` on the account, makes a
 * reference to the authenticator function, and rotates the account to it, which detaches the
 * public key.
 */
export function rotateToPasswordTransaction(
    account: string,
    deployment: Deployment,
    password: string,
) {
    const tx = new Transaction();
    tx.moveCall({
        target: `${deployment.packageId}::${PASSWORD_MODULE}::set_password_hash`,
        arguments: [tx.object(account), tx.pure.vector('u8', passwordHash(password))],
    });
    // The framework checks in the package metadata that `authenticate` is an authenticator
    // function for a `SmartAccount`, and only then returns a reference to it.
    const authenticator = tx.moveCall({
        target: `${FRAMEWORK}::authenticator_function::create_auth_function_ref_v1`,
        typeArguments: [SMART_ACCOUNT_TYPE],
        arguments: [
            tx.object(deployment.metadataId),
            tx.pure.string(PASSWORD_MODULE),
            tx.pure.string(PASSWORD_FUNCTION),
        ],
    });
    tx.moveCall({
        target: `${FRAMEWORK}::smart_account_builtin_authenticator::rotate_to_custom_authenticator_v1`,
        arguments: [tx.object(account), authenticator],
    });
    tx.setSender(account);
    return tx;
}

/**
 * The transaction in which `account` switches from the password authenticator of `deployment`
 * back to the built-in one, with the key of `keypair`. It removes the password hash too.
 */
export async function rotateToBuiltinTransaction(
    client: IotaClient,
    account: string,
    keypair: Ed25519Keypair,
    deployment: Deployment,
) {
    const proof = await makeKeyProof(client, account, keypair);
    const tx = new Transaction();
    tx.moveCall({
        target: `${FRAMEWORK}::smart_account_builtin_authenticator::rotate_to_builtin_authenticator_v1`,
        arguments: [
            tx.object(account),
            publicKeyArgument(tx, keypair),
            tx.pure.vector('u8', proof.signature),
            tx.pure.u64(proof.fields.validUntilEpoch),
        ],
    });
    tx.moveCall({
        target: `${deployment.packageId}::${PASSWORD_MODULE}::remove_password_hash`,
        arguments: [tx.object(account)],
    });
    tx.setSender(account);
    await payWithGasCoinOf(client, tx, proof);
    return { tx, proof };
}
