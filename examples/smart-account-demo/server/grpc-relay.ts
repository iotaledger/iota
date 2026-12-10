// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Relays `StateService.ListSmartAccountsByKey` from the browser to a node's gRPC endpoint.
//!
//! A node serves native gRPC over HTTP/2, which a web page cannot call. This relay runs in the
//! dev server: the page posts JSON to it, it makes the gRPC call and answers with JSON. The page
//! names one of the demo's networks, not an endpoint, so the relay calls only their nodes.

import { fileURLToPath } from 'node:url';

import * as grpc from '@grpc/grpc-js';
import * as protoLoader from '@grpc/proto-loader';
import type { Plugin } from 'vite';

import { GRPC_RELAY_PATH, NETWORKS } from '../src/lib/config.js';

const PROTO_DIR = fileURLToPath(new URL('../proto', import.meta.url));

/** The largest request body the relay reads. A lookup request is well below it. */
const MAX_BODY_BYTES = 4096;

export interface GrpcLookupRequest {
    /** The name of one of the demo's networks, for example `devnet`. */
    network: string;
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

/** Returns `body` as a lookup request, or throws if it is not one. */
function parseRequest(body: unknown): GrpcLookupRequest {
    const { network, scheme, rawBytesHex } = (body ?? {}) as Record<string, unknown>;
    if (typeof network !== 'string' || !Object.hasOwn(NETWORKS, network)) {
        throw new Error(`unknown network, expected one of: ${Object.keys(NETWORKS).join(', ')}`);
    }
    if (typeof scheme !== 'number' || !Number.isInteger(scheme) || scheme < 0 || scheme > 255) {
        throw new Error('scheme must be a signature scheme flag');
    }
    if (typeof rawBytesHex !== 'string' || !/^([0-9a-fA-F]{2}){1,1024}$/.test(rawBytesHex)) {
        throw new Error('rawBytesHex must be the public key as hex');
    }
    return { network, scheme, rawBytesHex };
}

/** Calls `ListSmartAccountsByKey` on the gRPC endpoint of `request.network`. */
export function listSmartAccountsByKey(request: GrpcLookupRequest): Promise<GrpcLookupResponse> {
    const { network, scheme, rawBytesHex } = parseRequest(request);
    const url = new URL(NETWORKS[network].grpcUrl);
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
                scheme,
                raw_bytes: Buffer.from(rawBytesHex, 'hex'),
                // Only the reference of each account, not its contents.
                read_mask: { paths: ['reference'] },
            },
            (error, response) => {
                client.close();
                if (error) {
                    reject(new Error(`gRPC ${grpc.status[error.code]}: ${error.details}`));
                    return;
                }
                try {
                    resolve({
                        accounts: response.smart_accounts.map((object) => {
                            const reference = object.reference;
                            if (!reference?.object_id || reference.version === undefined) {
                                throw new Error('the node returned an account without a reference');
                            }
                            return {
                                objectId: `0x${reference.object_id.object_id.toString('hex')}`,
                                version: String(reference.version),
                            };
                        }),
                    });
                } catch (error) {
                    reject(error);
                }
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
                const answer = (status: number, body: unknown) => {
                    res.statusCode = status;
                    res.setHeader('content-type', 'application/json');
                    res.end(JSON.stringify(body));
                };
                if (req.method !== 'POST') {
                    answer(405, { error: 'POST only' });
                    return;
                }
                if (!req.headers['content-type']?.startsWith('application/json')) {
                    answer(415, { error: 'the body must be application/json' });
                    return;
                }
                const chunks: Buffer[] = [];
                let size = 0;
                req.on('data', (chunk: Buffer) => {
                    if (res.writableEnded) return;
                    size += chunk.length;
                    if (size > MAX_BODY_BYTES) {
                        answer(413, { error: 'the body is too large' });
                        req.destroy();
                        return;
                    }
                    chunks.push(chunk);
                });
                req.on('end', async () => {
                    if (res.writableEnded) return;
                    let request: GrpcLookupRequest;
                    try {
                        request = parseRequest(JSON.parse(Buffer.concat(chunks).toString('utf8')));
                    } catch (error) {
                        answer(400, { error: String((error as Error).message) });
                        return;
                    }
                    try {
                        answer(200, await listSmartAccountsByKey(request));
                    } catch (error) {
                        answer(502, { error: String((error as Error).message) });
                    }
                });
            });
        },
    };
}
