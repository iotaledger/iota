// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

/** The endpoints of the network the demo runs on. */
export interface Network {
    name: string;
    jsonRpcUrl: string;
    graphqlUrl: string;
    /** Native gRPC. A browser reaches it through the relay of the dev server. */
    grpcUrl: string;
    /**
     * Where test funds come from. On devnet this is a website the user visits; a local
     * network has a faucet API the demo calls.
     */
    faucet: { kind: 'website'; url: string } | { kind: 'api'; url: string };
    /** The block explorer, or `null` if none shows this network. */
    explorerUrl: string | null;
}

export const DEVNET: Network = {
    name: 'devnet',
    jsonRpcUrl: 'https://api.devnet.iota.cafe',
    graphqlUrl: 'https://graphql.devnet.iota.cafe',
    grpcUrl: 'https://grpc.devnet.iota.cafe',
    faucet: { kind: 'website', url: 'https://faucet.devnet.iota.cafe' },
    explorerUrl: 'https://explorer.iota.org',
};

/** A network started with `iota-localnet start --force-regenesis --with-faucet`. */
export const LOCALNET: Network = {
    name: 'localnet',
    jsonRpcUrl: 'http://127.0.0.1:9000',
    graphqlUrl: 'http://127.0.0.1:9125',
    grpcUrl: 'http://127.0.0.1:50051',
    faucet: { kind: 'api', url: 'http://127.0.0.1:9123' },
    explorerUrl: null,
};

export const NETWORKS: Record<string, Network> = { devnet: DEVNET, localnet: LOCALNET };

export const FRAMEWORK = '0x2';
export const SMART_ACCOUNT_TYPE =
    '0x0000000000000000000000000000000000000000000000000000000000000002::smart_account::SmartAccount';

/** The path of the dev server route that relays `ListSmartAccountsByKey` to the gRPC endpoint. */
export const GRPC_RELAY_PATH = '/relay/grpc/list-smart-accounts-by-key';

export const NANOS_PER_IOTA = 1_000_000_000n;

/** The explorer page of `id`, or `null` if no explorer shows the network. */
export function explorerLink(
    network: Network,
    kind: 'txblock' | 'object' | 'address',
    id: string,
): string | null {
    return network.explorerUrl && `${network.explorerUrl}/${kind}/${id}?network=${network.name}`;
}
