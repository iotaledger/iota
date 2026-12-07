// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Relays `StateService.ListSmartAccountsByKey` from the browser to a node's gRPC endpoint.
//!
//! A node serves native gRPC over HTTP/2, which a web page cannot call. This relay runs in the
//! dev server: the page posts JSON to it, it makes the gRPC call and answers with JSON.

import { fileURLToPath } from 'node:url';

import * as grpc from '@grpc/grpc-js';
import * as protoLoader from '@grpc/proto-loader';
import type { Plugin } from 'vite';

import { GRPC_RELAY_PATH } from '../src/lib/config.js';

const PROTO_DIR = fileURLToPath(new URL('../proto', import.meta.url));

export interface GrpcLookupRequest {
    /** The gRPC endpoint of the node, for example `https://grpc.devnet.iota.cafe`. */
    grpcUrl: string;
    /** Signature scheme flag of the public key. */
    scheme: number;
    /** The public key without the scheme flag, as hex. */
    rawBytesHex: string;
}

export interface GrpcLookupResponse {
    /** The `SmartAccount`s the key is attached to. */
    accounts: { objectId: string; version: string }[];
}

interface GrpcObject {
    reference?: { object_id?: { object_id: Buffer }; version?: string };
}

type StateServiceClient = grpc.Client & {
    ListSmartAccountsByKey(
        request: unknown,
        callback: (
            error: grpc.ServiceError | null,
            response: { smart_accounts: GrpcObject[] },
        ) => void,
    ): void;
};

let StateService: grpc.ServiceClientConstructor | undefined;

function stateService(): grpc.ServiceClientConstructor {
    if (!StateService) {
        const definition = protoLoader.loadSync('iota/grpc/v1/state_service.proto', {
            includeDirs: [PROTO_DIR],
            // Keep the field names of the .proto files, such as `raw_bytes`.
            keepCase: true,
            longs: String,
            defaults: true,
        });
        const loaded = grpc.loadPackageDefinition(definition) as unknown as {
            iota: {
                grpc: {
                    v1: { state_service: { StateService: grpc.ServiceClientConstructor } };
                };
            };
        };
        StateService = loaded.iota.grpc.v1.state_service.StateService;
    }
    return StateService;
}

/** Calls `ListSmartAccountsByKey` on the node at `grpcUrl`. */
export function listSmartAccountsByKey(request: GrpcLookupRequest): Promise<GrpcLookupResponse> {
    const url = new URL(request.grpcUrl);
    const tls = url.protocol === 'https:';
    const target = `${url.hostname}:${url.port || (tls ? 443 : 80)}`;
    const Client = stateService();
    const client = new Client(
        target,
        tls ? grpc.credentials.createSsl() : grpc.credentials.createInsecure(),
    ) as unknown as StateServiceClient;

    return new Promise((resolve, reject) => {
        client.ListSmartAccountsByKey(
            {
                scheme: request.scheme,
                raw_bytes: Buffer.from(request.rawBytesHex, 'hex'),
                // Only the reference of each account, not its contents.
                read_mask: { paths: ['reference'] },
            },
            (error, response) => {
                client.close();
                if (error) {
                    reject(new Error(`gRPC ${grpc.status[error.code]}: ${error.details}`));
                    return;
                }
                resolve({
                    accounts: response.smart_accounts.map((object) => ({
                        objectId: `0x${object.reference!.object_id!.object_id.toString('hex')}`,
                        version: String(object.reference!.version),
                    })),
                });
            },
        );
    });
}

/** Adds the relay route to the Vite dev server. */
export function grpcRelay(): Plugin {
    return {
        name: 'grpc-relay',
        configureServer(server) {
            server.middlewares.use(GRPC_RELAY_PATH, (req, res) => {
                const chunks: Buffer[] = [];
                req.on('data', (chunk: Buffer) => chunks.push(chunk));
                req.on('end', async () => {
                    res.setHeader('content-type', 'application/json');
                    try {
                        const request = JSON.parse(Buffer.concat(chunks).toString('utf8'));
                        res.end(JSON.stringify(await listSmartAccountsByKey(request)));
                    } catch (error) {
                        res.statusCode = 502;
                        res.end(JSON.stringify({ error: String((error as Error).message) }));
                    }
                });
            });
        },
    };
}
