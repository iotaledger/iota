// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The three lookups a wallet that holds only a public key can use to find the
//! `SmartAccount`s the key is attached to: JSON-RPC, GraphQL and gRPC.
//!
//! Each returns the request it made next to the accounts, so the demo can show both.

import { toHex } from '@iota/bcs';

import type { Network } from './config.js';
import { GRPC_RELAY_PATH } from './config.js';
import { keyId } from './encoding.js';

export interface Lookup {
    api: 'JSON-RPC' | 'GraphQL' | 'gRPC';
    /** The endpoint the request went to. */
    endpoint: string;
    /** The request, as text for display. */
    request: string;
    /** The response, as text for display. */
    response: string;
    /** The IDs of the accounts found. An account's ID is its address. */
    accounts: string[];
    /**
     * Accounts the API returned that no longer hold the key, once checked against the
     * accounts themselves.
     */
    stale?: string[];
}

async function postJson(url: string, body: unknown): Promise<unknown> {
    let response: Response;
    try {
        response = await fetch(url, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify(body),
        });
    } catch {
        throw new Error(`Could not reach ${url}.`);
    }
    return response.json();
}

const pretty = (value: unknown) => JSON.stringify(value, null, 2);

/** `iotax_getSmartAccounts`: takes the hash of the key, returns account IDs. */
export async function lookupJsonRpc(
    network: Network,
    scheme: number,
    rawPublicKey: Uint8Array,
): Promise<Lookup> {
    const request = {
        jsonrpc: '2.0',
        id: 1,
        method: 'iotax_getSmartAccounts',
        params: [keyId(scheme, rawPublicKey), null, 50],
    };
    const response = (await postJson(network.jsonRpcUrl, request)) as {
        result?: { data: string[] };
        error?: { message: string };
    };
    if (!response.result) {
        throw new Error(response.error?.message ?? 'the JSON-RPC lookup failed');
    }
    return {
        api: 'JSON-RPC',
        endpoint: network.jsonRpcUrl,
        request: pretty(request),
        response: pretty(response),
        accounts: response.result.data,
    };
}

/** The `smartAccounts` query: takes the hash of the key, returns the account objects. */
export async function lookupGraphql(
    network: Network,
    scheme: number,
    rawPublicKey: Uint8Array,
): Promise<Lookup> {
    const query = `query ($keyId: String!) {
  smartAccounts(first: 50, filter: { keyId: $keyId }) {
    nodes {
      address
      version
    }
  }
}`;
    const variables = { keyId: keyId(scheme, rawPublicKey) };
    const response = (await postJson(network.graphqlUrl, { query, variables })) as {
        data?: { smartAccounts: { nodes: { address: string }[] } };
        errors?: { message: string }[];
    };
    if (!response.data || response.errors?.length) {
        throw new Error(response.errors?.[0]?.message ?? 'the GraphQL lookup failed');
    }
    return {
        api: 'GraphQL',
        endpoint: network.graphqlUrl,
        request: `${query}\n\nvariables: ${pretty(variables)}`,
        response: pretty(response),
        accounts: response.data.smartAccounts.nodes.map((node) => node.address),
    };
}

/**
 * `StateService.ListSmartAccountsByKey`: takes the key itself, returns the account objects.
 *
 * A web page cannot make a native gRPC call, so this goes through the relay of the dev server.
 */
export async function lookupGrpc(
    network: Network,
    scheme: number,
    rawPublicKey: Uint8Array,
): Promise<Lookup> {
    const rawBytesHex = toHex(rawPublicKey);
    const response = (await postJson(GRPC_RELAY_PATH, {
        network: network.name,
        scheme,
        rawBytesHex,
    })) as { accounts?: { objectId: string; version: string }[]; error?: string };
    if (!response.accounts) {
        throw new Error(response.error ?? 'the gRPC lookup failed');
    }
    return {
        api: 'gRPC',
        endpoint: network.grpcUrl,
        request: `iota.grpc.v1.state_service.StateService/ListSmartAccountsByKey
{
  scheme: ${scheme},
  raw_bytes: 0x${rawBytesHex},
  read_mask: { paths: ["reference"] }
}`,
        response: pretty({ smart_accounts: response.accounts }),
        accounts: response.accounts.map((account) => account.objectId),
    };
}
