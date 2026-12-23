// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Walks every step of the demo against a network, from Node, and checks the outcome of each.
//!
//!     pnpm e2e              # a local network: iota-localnet start --force-regenesis --with-faucet
//!     NETWORK=devnet pnpm e2e
//!
//! On devnet the faucet is a website: the script prints the address to fund and waits.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

import { toHex } from '@iota/bcs';
import { IotaClient } from '@iota/iota-sdk/client';
import { getFaucetWebsiteUrl, requestIotaFromFaucet } from '@iota/iota-sdk/faucet';
import { Ed25519Keypair } from '@iota/iota-sdk/keypairs/ed25519';
import type { Transaction } from '@iota/iota-sdk/transactions';

import { listSmartAccountsByKey } from '../server/grpc-relay.js';
import { readAccount } from '../src/lib/account.js';
import type { Authentication, GasPaid } from '../src/lib/authenticate.js';
import { executeSigned, signTransaction } from '../src/lib/authenticate.js';
import { buildClaimTransaction, claimGasBudget } from '../src/lib/claim.js';
import { NETWORKS } from '../src/lib/config.js';
import { lookupGraphql, lookupJsonRpc } from '../src/lib/discovery.js';
import { SCHEME_FLAG } from '../src/lib/encoding.js';
import {
    deploymentOf,
    publishTransaction,
    rotatePublicKeyTransaction,
    rotateToBuiltinTransaction,
    rotateToPasswordTransaction,
    setAccountGasBudget,
    transferTransaction,
} from '../src/lib/transactions.js';

const network = NETWORKS[process.env.NETWORK ?? 'localnet'];
const client = new IotaClient({ url: network.jsonRpcUrl });
const compiled = JSON.parse(
    readFileSync(
        new URL('../src/lib/generated/password_authenticator.json', import.meta.url),
        'utf8',
    ),
);
const RECIPIENT = `0x${'ab'.repeat(32)}`;
const AMOUNT = 100_000_000n;
const PASSWORD = toHex(crypto.getRandomValues(new Uint8Array(16)));

const step = (title: string) => console.log(`\n== ${title}`);
const iota = (nanos: bigint) => `${Number(nanos) / 1e9} IOTA`;
const gasLine = (gas: GasPaid) =>
    `computation ${iota(gas.computation)}, storage ${iota(gas.storage)}, rebate ${iota(gas.storageRebate)}, net ${iota(gas.net)}`;

async function send(tx: Transaction, authentication: Authentication) {
    if (authentication.kind !== 'plain') {
        await setAccountGasBudget(client, tx);
    }
    const bytes = await tx.build({ client });
    const executed = await executeSigned(
        client,
        await signTransaction(client, bytes, authentication),
    );
    assert.ok(executed.success, executed.error);
    return executed;
}

async function refused(tx: Transaction, authentication: Authentication): Promise<string> {
    try {
        const bytes = await tx.build({ client });
        await executeSigned(client, await signTransaction(client, bytes, authentication));
    } catch (error) {
        return String((error as Error).message)
            .split('\n')
            .pop()!;
    }
    assert.fail('the node accepted a transaction it must refuse');
}

async function accountsOf(keypair: Ed25519Keypair) {
    const raw = keypair.getPublicKey().toRawBytes();
    const found: Record<string, string[]> = {
        'JSON-RPC': (await lookupJsonRpc(network, SCHEME_FLAG.ed25519, raw)).accounts,
        gRPC: (
            await listSmartAccountsByKey({
                network: network.name,
                scheme: SCHEME_FLAG.ed25519,
                rawBytesHex: toHex(raw),
            })
        ).accounts.map((account) => account.objectId),
    };
    try {
        found.GraphQL = (await lookupGraphql(network, SCHEME_FLAG.ed25519, raw)).accounts;
    } catch (error) {
        console.log(`   GraphQL skipped: ${(error as Error).message}`);
    }
    return found;
}

// The GraphQL service reads from the indexer, which is a little behind the node.
async function eventually(check: () => Promise<void>) {
    for (let attempt = 0; ; attempt++) {
        try {
            return await check();
        } catch (error) {
            if (attempt === 20) throw error;
            await new Promise((resolve) => setTimeout(resolve, 1000));
        }
    }
}

step(`A plain address on ${network.name}`);
const key = new Ed25519Keypair();
const address = key.toIotaAddress();
console.log(`   address ${address}`);
if (network.faucet.kind === 'api') {
    await requestIotaFromFaucet({ host: network.faucet.url, recipient: address });
} else {
    console.log(`   fund it at ${getFaucetWebsiteUrl(network.faucet.url, address)} — waiting…`);
    while (BigInt((await client.getBalance({ owner: address })).totalBalance) === 0n) {
        await new Promise((resolve) => setTimeout(resolve, 3000));
    }
}
assert.equal((await readAccount(client, address)).kind, 'plain');
// The first transfer merges the faucet's coins, which earns a storage rebate. The second
// one is the baseline.
await send(transferTransaction(address, RECIPIENT, AMOUNT), { kind: 'plain', keypair: key });
const plain = await send(transferTransaction(address, RECIPIENT, AMOUNT), {
    kind: 'plain',
    keypair: key,
});
console.log(`   transfer with a plain signature: ${gasLine(plain.gas)}`);

step('Claim the address');
const claim = async () => {
    const gasPrice = await client.getReferenceGasPrice();
    const [coin] = (await client.getCoins({ owner: address })).data;
    const raw = key.getPublicKey().toRawBytes();
    const bytes = buildClaimTransaction({
        sender: address,
        publicKeyScheme: SCHEME_FLAG.ed25519,
        publicKeyRawBytes: raw,
        gasCoin: { objectId: coin.coinObjectId, version: coin.version, digest: coin.digest },
        gasPrice,
        gasBudget: (await claimGasBudget(client, gasPrice, raw.length)).total,
    });
    return executeSigned(
        client,
        await signTransaction(client, bytes, { kind: 'plain', keypair: key }),
    );
};
const claimed = await claim();
assert.ok(claimed.success, claimed.error);
console.log(`   claim: ${gasLine(claimed.gas)}`);
let state = await readAccount(client, address);
assert.equal(state.kind, 'smartAccount');
assert.ok(state.kind === 'smartAccount' && state.builtin);
assert.deepEqual(state.publicKey?.rawBytes, key.getPublicKey().toRawBytes());
console.log(`   the account object has the address as its ID: ${state.address === address}`);
console.log(
    `   a second claim is refused: ${await claim().then(
        () => assert.fail(),
        (e) => String(e.message).split('\n').pop(),
    )}`,
);
console.log(
    `   a plain signature is refused: ${await refused(transferTransaction(address, RECIPIENT, AMOUNT), { kind: 'plain', keypair: key })}`,
);

step('Send with the built-in authenticator');
const builtin = await send(transferTransaction(address, RECIPIENT, AMOUNT), {
    kind: 'builtin',
    keypair: key,
    account: address,
});
console.log(`   transfer with the built-in authenticator: ${gasLine(builtin.gas)}`);
assert.equal(builtin.signed.anatomy.kind, 'moveAuthenticator');

step('Find the account from the public key');
await eventually(async () => {
    const found = await accountsOf(key);
    for (const [api, accounts] of Object.entries(found)) {
        assert.deepEqual(accounts, [address], api);
    }
    console.log(`   found by ${Object.keys(found).join(', ')}`);
});

step('Rotate the key');
const key2 = new Ed25519Keypair();
const rotation = await rotatePublicKeyTransaction(client, address, key2);
console.log(rotation.proof.message.replace(/^/gm, '   | '));
await send(rotation.tx, { kind: 'builtin', keypair: key, account: address });
state = await readAccount(client, address);
assert.ok(state.kind === 'smartAccount');
assert.deepEqual(state.publicKey?.rawBytes, key2.getPublicKey().toRawBytes());
console.log(
    `   the old key is refused: ${await refused(transferTransaction(address, RECIPIENT, AMOUNT), { kind: 'builtin', keypair: key, account: address })}`,
);
await send(transferTransaction(address, RECIPIENT, AMOUNT), {
    kind: 'builtin',
    keypair: key2,
    account: address,
});
console.log('   the new key sends from the same address');
await eventually(async () => {
    for (const [api, accounts] of Object.entries(await accountsOf(key)))
        assert.deepEqual(accounts, [], api);
    for (const [api, accounts] of Object.entries(await accountsOf(key2)))
        assert.deepEqual(accounts, [address], api);
    console.log('   the lookups return the account for the new key and nothing for the old one');
});

step('Switch to the password authenticator');
const published = await send(publishTransaction(address, compiled), {
    kind: 'builtin',
    keypair: key2,
    account: address,
});
const deployment = deploymentOf(published.response);
console.log(`   published ${deployment.packageId}: ${gasLine(published.gas)}`);
await send(rotateToPasswordTransaction(address, deployment, PASSWORD), {
    kind: 'builtin',
    keypair: key2,
    account: address,
});
state = await readAccount(client, address);
assert.ok(state.kind === 'smartAccount' && !state.builtin && !state.publicKey);
assert.equal(state.authenticator.package, deployment.packageId);
const withPassword = await send(transferTransaction(address, RECIPIENT, AMOUNT), {
    kind: 'password',
    password: PASSWORD,
    account: address,
});
console.log(`   transfer with the password: ${gasLine(withPassword.gas)}`);
console.log(
    `   a wrong password is refused: ${await refused(transferTransaction(address, RECIPIENT, AMOUNT), { kind: 'password', password: `${PASSWORD}x`, account: address })}`,
);
console.log(
    `   the key is refused: ${await refused(transferTransaction(address, RECIPIENT, AMOUNT), { kind: 'builtin', keypair: key2, account: address })}`,
);

step('Switch back to the built-in authenticator, with the first key');
const back = await rotateToBuiltinTransaction(client, address, key, deployment);
await send(back.tx, { kind: 'password', password: PASSWORD, account: address });
state = await readAccount(client, address);
assert.ok(state.kind === 'smartAccount' && state.builtin);
await send(transferTransaction(address, RECIPIENT, AMOUNT), {
    kind: 'builtin',
    keypair: key,
    account: address,
});
console.log('   the first key sends again');

step('Gas for the same transfer');
console.log(`   plain signature         ${gasLine(plain.gas)}`);
console.log(`   built-in authenticator  ${gasLine(builtin.gas)}`);
console.log(`   password authenticator  ${gasLine(withPassword.gas)}`);
console.log('\nall steps passed');
