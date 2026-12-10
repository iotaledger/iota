// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The wallet of the demo: its keys, what it knows about its address on chain, and the
//! actions of each step. It has no UI code; the React components render its snapshot.

import { toHex } from '@iota/bcs';
import { IotaClient } from '@iota/iota-sdk/client';
import { getFaucetWebsiteUrl, requestIotaFromFaucet } from '@iota/iota-sdk/faucet';
import { Ed25519Keypair } from '@iota/iota-sdk/keypairs/ed25519';
import type { Transaction } from '@iota/iota-sdk/transactions';

import type { AccountState } from './account.js';
import { readAccount } from './account.js';
import type { Authentication, ExecutedTransaction } from './authenticate.js';
import { executeSigned, signTransaction } from './authenticate.js';
import type { ClaimGasBudget } from './claim.js';
import { buildClaimTransaction, claimGasBudget } from './claim.js';
import type { Network } from './config.js';
import type { Lookup } from './discovery.js';
import { lookupGraphql, lookupGrpc, lookupJsonRpc } from './discovery.js';
import type { ObjectRef } from './encoding.js';
import { SCHEME_FLAG, keyId } from './encoding.js';
import type { CompiledPackage, Deployment } from './transactions.js';
import {
    deploymentOf,
    publishTransaction,
    setAccountGasBudget,
    rotatePublicKeyTransaction,
    rotateToBuiltinTransaction,
    rotateToPasswordTransaction,
    transferTransaction,
} from './transactions.js';

export type Action = 'transfer' | 'claim' | 'rotateKey' | 'publish' | 'toPassword' | 'toBuiltin';

/** A transaction the wallet sent, as kept in the browser's storage. */
export interface LogEntry {
    digest: string;
    action: Action;
    title: string;
    /** How the transaction was authenticated. */
    auth: Authentication['kind'];
    /** Gas paid, in nanos. */
    gas: { computation: string; storage: string; storageRebate: string; net: string };
    time: number;
    /** The serialized signature of the transaction, Base64. */
    signature: string;
    /** The text of the key proof, for a transaction that attaches a key. */
    keyProof?: string;
    /** The gas budget of a claim, and how it is made up. */
    claimBudget?: { computation: string; storage: string; total: string };
}

/** A key the wallet holds. */
export interface WalletKey {
    /** The raw public key, hex. */
    publicKey: string;
    /** The hash the node indexes the key under, Base58. */
    keyId: string;
    /** The address the key derives. Only the first key's address is the wallet's address. */
    derivedAddress: string;
}

/** Everything the UI shows, read in one go. */
export interface Snapshot {
    address: string;
    /** The first bytes of the network's chain identifier, hex. */
    chainId: string;
    account: AccountState;
    balance: bigint;
    coins: { objectId: string; balance: bigint }[];
    keys: WalletKey[];
    /** The index of the key attached to the account, or of the first key for a plain address. */
    activeKey: number | null;
    /** The password authenticator package on this network, if it is published. */
    deployment: Deployment | null;
    /** The password the wallet remembers for the password authenticator. */
    password: string | null;
    log: LogEntry[];
}

interface Stored {
    secrets: string[];
    password: string | null;
    /** Published packages, by chain identifier. */
    deployments: Record<string, Deployment>;
    log: LogEntry[];
}

/** Where the session keeps its keys and its log. `localStorage` in the browser. */
export interface SessionStorage {
    getItem(key: string): string | null;
    setItem(key: string, value: string): void;
}

export class Session {
    readonly client: IotaClient;
    private keypairs: Ed25519Keypair[];
    private stored: Stored;
    private chainId: string | undefined;
    /** The action running now. Actions run one at a time, since they share the gas coins. */
    private running: Promise<unknown> = Promise.resolve();

    constructor(
        readonly network: Network,
        private readonly storage: SessionStorage,
        private readonly compiled: CompiledPackage,
    ) {
        this.client = new IotaClient({ url: network.jsonRpcUrl });
        const saved = storage.getItem(this.storageKey);
        this.stored = saved
            ? JSON.parse(saved)
            : {
                  secrets: [new Ed25519Keypair().getSecretKey()],
                  password: null,
                  deployments: {},
                  log: [],
              };
        this.keypairs = this.stored.secrets.map((secret) => Ed25519Keypair.fromSecretKey(secret));
        this.save();
    }

    private get storageKey() {
        return `smart-account-demo:${this.network.name}`;
    }

    private save() {
        this.storage.setItem(this.storageKey, JSON.stringify(this.stored));
    }

    /** The wallet's address: the one its first key derives. It never changes. */
    get address(): string {
        return this.keypairs[0].toIotaAddress();
    }

    /** Forgets the keys and the log, and starts over with a new key. */
    reset() {
        this.stored = {
            secrets: [new Ed25519Keypair().getSecretKey()],
            password: null,
            // A published package stays published.
            deployments: this.stored.deployments,
            log: [],
        };
        this.keypairs = this.stored.secrets.map((secret) => Ed25519Keypair.fromSecretKey(secret));
        this.save();
    }

    keypair(index: number): Ed25519Keypair {
        return this.keypairs[index];
    }

    private walletKeys(): WalletKey[] {
        return this.keypairs.map((keypair) => {
            const raw = keypair.getPublicKey().toRawBytes();
            return {
                publicKey: toHex(raw),
                keyId: keyId(SCHEME_FLAG.ed25519, raw),
                derivedAddress: keypair.toIotaAddress(),
            };
        });
    }

    private async deployment(): Promise<Deployment | null> {
        this.chainId ??= await this.client.getChainIdentifier();
        const deployment = this.stored.deployments[this.chainId];
        if (!deployment) {
            return null;
        }
        // A test network can be reset, which removes the package.
        const object = await this.client.getObject({ id: deployment.packageId });
        return object.data ? deployment : null;
    }

    /** Reads the wallet's state from the network. */
    async snapshot(): Promise<Snapshot> {
        const address = this.address;
        const [account, coins, deployment] = await Promise.all([
            readAccount(this.client, address),
            this.client.getCoins({ owner: address }),
            this.deployment(),
        ]);

        let activeKey: number | null = null;
        if (account.kind === 'plain') {
            activeKey = 0;
        } else if (account.publicKey) {
            const attached = toHex(account.publicKey.rawBytes);
            const index = this.walletKeys().findIndex((key) => key.publicKey === attached);
            activeKey = index === -1 ? null : index;
        }

        const sorted = coins.data
            .map((coin) => ({ objectId: coin.coinObjectId, balance: BigInt(coin.balance) }))
            .sort((a, b) => (a.balance < b.balance ? 1 : -1));
        this.chainId ??= await this.client.getChainIdentifier();
        return {
            address,
            chainId: this.chainId,
            account,
            balance: sorted.reduce((sum, coin) => sum + coin.balance, 0n),
            coins: sorted,
            keys: this.walletKeys(),
            activeKey,
            deployment,
            password: this.stored.password,
            log: this.stored.log,
        };
    }

    /** The way the account authenticates right now. */
    private async currentAuthentication(password?: string): Promise<Authentication> {
        const { account, activeKey } = await this.snapshot();
        if (account.kind === 'plain') {
            return { kind: 'plain', keypair: this.keypairs[0] };
        }
        if (account.builtin) {
            if (activeKey === null) {
                throw new Error('this wallet does not hold the key attached to the account');
            }
            return { kind: 'builtin', keypair: this.keypairs[activeKey], account: account.address };
        }
        const known = password ?? this.stored.password;
        if (!known) {
            throw new Error('the account is unlocked by a password: enter it');
        }
        return { kind: 'password', password: known, account: account.address };
    }

    /** The account's coin with the largest balance, which pays for gas. */
    private async gasCoin(): Promise<ObjectRef> {
        const coins = await this.client.getCoins({ owner: this.address });
        const coin = coins.data.sort((a, b) => (BigInt(a.balance) < BigInt(b.balance) ? 1 : -1))[0];
        if (!coin) {
            throw new Error('the address has no IOTA yet: get test funds first');
        }
        return { objectId: coin.coinObjectId, version: coin.version, digest: coin.digest };
    }

    /** Runs `action` once the action running now, if any, has ended. */
    private exclusive<T>(action: () => Promise<T>): Promise<T> {
        const result = this.running.then(action, action);
        this.running = result.catch(() => undefined);
        return result;
    }

    private async run(
        action: Action,
        title: string,
        transaction: Transaction | Uint8Array,
        authentication: Authentication,
        extra: Partial<LogEntry> = {},
    ): Promise<ExecutedTransaction> {
        if (!(transaction instanceof Uint8Array) && authentication.kind !== 'plain') {
            await setAccountGasBudget(this.client, transaction);
        }
        const bytes =
            transaction instanceof Uint8Array
                ? transaction
                : await transaction.build({ client: this.client });
        const signed = await signTransaction(this.client, bytes, authentication);
        const executed = await executeSigned(this.client, signed);
        if (!executed.success) {
            throw new Error(executed.error ?? 'the transaction failed');
        }
        this.stored.log.unshift({
            digest: executed.digest,
            action,
            title,
            auth: authentication.kind,
            gas: {
                computation: String(executed.gas.computation),
                storage: String(executed.gas.storage),
                storageRebate: String(executed.gas.storageRebate),
                net: String(executed.gas.net),
            },
            time: Date.now(),
            signature: signed.signature,
            ...extra,
        });
        this.save();
        return executed;
    }

    /** The page where the user gets test funds, or `null` if the wallet can ask by itself. */
    faucetWebsite(): string | null {
        return this.network.faucet.kind === 'website'
            ? getFaucetWebsiteUrl(this.network.faucet.url, this.address)
            : null;
    }

    /** Asks the faucet API of a local network for funds. */
    async requestFunds() {
        const faucet = this.network.faucet;
        if (faucet.kind !== 'api') {
            throw new Error('this network has no faucet API');
        }
        await this.exclusive(() =>
            requestIotaFromFaucet({ host: faucet.url, recipient: this.address }),
        );
    }

    /**
     * Sends `amount` nanos to `recipient`. `authentication` overrides the way the account
     * authenticates, to show what the node refuses.
     */
    send(
        recipient: string,
        amount: bigint,
        options: { authentication?: Authentication; password?: string } = {},
    ) {
        return this.exclusive(() => this.sendNow(recipient, amount, options));
    }

    private async sendNow(
        recipient: string,
        amount: bigint,
        options: { authentication?: Authentication; password?: string },
    ) {
        const authentication =
            options.authentication ?? (await this.currentAuthentication(options.password));
        const tx = transferTransaction(this.address, recipient, amount);
        // One gas coin, so that every transfer does the same work and the gas of two
        // transfers can be compared.
        tx.setGasPayment([await this.gasCoin()]);
        return this.run('transfer', `Send ${Number(amount) / 1e9} IOTA`, tx, authentication);
    }

    /** What the claim transaction of this wallet holds, before it is sent. */
    async claimPreview(): Promise<{ budget: ClaimGasBudget; gasPrice: bigint }> {
        const gasPrice = await this.client.getReferenceGasPrice();
        const keyLength = this.keypairs[0].getPublicKey().toRawBytes().length;
        const budget = await claimGasBudget(this.client, gasPrice, keyLength);
        return { budget, gasPrice };
    }

    /** Claims the wallet's address: turns it into a `SmartAccount`. */
    claim() {
        return this.exclusive(() => this.claimNow());
    }

    private async claimNow() {
        const keypair = this.keypairs[0];
        const raw = keypair.getPublicKey().toRawBytes();
        const { budget, gasPrice } = await this.claimPreview();
        const bytes = buildClaimTransaction({
            sender: this.address,
            publicKeyScheme: SCHEME_FLAG.ed25519,
            publicKeyRawBytes: raw,
            gasCoin: await this.gasCoin(),
            gasPrice,
            gasBudget: budget.total,
        });
        // The key signs the claim the plain way. That signature is the proof of ownership.
        return this.run(
            'claim',
            'Claim the address',
            bytes,
            { kind: 'plain', keypair },
            {
                claimBudget: {
                    computation: String(budget.computation),
                    storage: String(budget.storage),
                    total: String(budget.total),
                },
            },
        );
    }

    /** Replaces the account's key with a new one, which the wallet generates and keeps. */
    rotateKey() {
        return this.exclusive(() => this.rotateKeyNow());
    }

    private async rotateKeyNow() {
        const authentication = await this.currentAuthentication();
        const next = new Ed25519Keypair();
        // Kept before the transaction is sent, so the key is not lost if the page closes.
        this.keypairs.push(next);
        this.stored.secrets.push(next.getSecretKey());
        this.save();
        try {
            const { tx, proof } = await rotatePublicKeyTransaction(this.client, this.address, next);
            return await this.run('rotateKey', 'Rotate the key', tx, authentication, {
                keyProof: proof.message,
            });
        } catch (error) {
            // The transaction may have been executed even if waiting for its result failed:
            // forget the key only if the account does not hold it.
            const account = await readAccount(this.client, this.address).catch(() => null);
            const attached =
                account?.kind === 'smartAccount' && account.publicKey
                    ? toHex(account.publicKey.rawBytes)
                    : null;
            if (account && attached !== toHex(next.getPublicKey().toRawBytes())) {
                this.keypairs.pop();
                this.stored.secrets.pop();
                this.save();
            }
            throw error;
        }
    }

    /** Publishes the password authenticator package from this account. */
    publishAuthenticator() {
        return this.exclusive(() => this.publishAuthenticatorNow());
    }

    private async publishAuthenticatorNow() {
        const authentication = await this.currentAuthentication();
        const tx = publishTransaction(this.address, this.compiled);
        tx.setGasPayment([await this.gasCoin()]);
        const executed = await this.run('publish', 'Publish authenticator', tx, authentication);
        this.chainId ??= await this.client.getChainIdentifier();
        this.stored.deployments[this.chainId] = deploymentOf(executed.response);
        this.save();
        return executed;
    }

    /** Switches the account from the built-in authenticator to the password authenticator. */
    switchToPassword(password: string) {
        return this.exclusive(() => this.switchToPasswordNow(password));
    }

    private async switchToPasswordNow(password: string) {
        const deployment = await this.deployment();
        if (!deployment) {
            throw new Error('publish the password authenticator first');
        }
        const authentication = await this.currentAuthentication();
        const tx = rotateToPasswordTransaction(this.address, deployment, password);
        tx.setGasPayment([await this.gasCoin()]);
        const executed = await this.run('toPassword', 'Switch to password', tx, authentication);
        this.stored.password = password;
        this.save();
        return executed;
    }

    /** Switches the account back to the built-in authenticator, with the wallet's latest key. */
    switchToKey(password?: string) {
        return this.exclusive(() => this.switchToKeyNow(password));
    }

    private async switchToKeyNow(password?: string) {
        const deployment = await this.deployment();
        if (!deployment) {
            throw new Error('the password authenticator is not published on this network');
        }
        const authentication = await this.currentAuthentication(password);
        const keypair = this.keypairs[this.keypairs.length - 1];
        const { tx, proof } = await rotateToBuiltinTransaction(
            this.client,
            this.address,
            keypair,
            deployment,
        );
        const executed = await this.run('toBuiltin', 'Switch back to a key', tx, authentication, {
            keyProof: proof.message,
        });
        this.stored.password = null;
        this.save();
        return executed;
    }

    /**
     * Asks one API for the accounts the key at `keyIndex` is attached to, and keeps only those
     * that hold the key now: an index follows the chain, so it can lag a key change.
     */
    async lookup(api: Lookup['api'], keyIndex: number): Promise<Lookup> {
        const raw = this.keypairs[keyIndex].getPublicKey().toRawBytes();
        const lookup = await (api === 'JSON-RPC'
            ? lookupJsonRpc(this.network, SCHEME_FLAG.ed25519, raw)
            : api === 'GraphQL'
              ? lookupGraphql(this.network, SCHEME_FLAG.ed25519, raw)
              : lookupGrpc(this.network, SCHEME_FLAG.ed25519, raw));
        const holdsKey = await Promise.all(
            lookup.accounts.map(async (id) => {
                const account = await readAccount(this.client, id);
                return (
                    account.kind === 'smartAccount' &&
                    account.publicKey?.scheme === SCHEME_FLAG.ed25519 &&
                    toHex(account.publicKey.rawBytes) === toHex(raw)
                );
            }),
        );
        return {
            ...lookup,
            accounts: lookup.accounts.filter((_, index) => holdsKey[index]),
            stale: lookup.accounts.filter((_, index) => !holdsKey[index]),
        };
    }
}
