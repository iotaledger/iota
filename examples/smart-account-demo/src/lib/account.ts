// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Reads what an address is on chain: a plain address, or a `SmartAccount` with its
//! authenticator function and, for the built-in authenticator, its public key.

import type { IotaClient } from '@iota/iota-sdk/client';

/** The Move function the node calls to authenticate the account's transactions. */
export interface AuthenticatorRef {
    package: string;
    module: string;
    function: string;
}

/** A dynamic field of the account object. */
export interface AccountField {
    /** The type of the field's name, which identifies the field. */
    nameType: string;
    valueType: string;
    objectId: string;
}

export interface SmartAccountState {
    kind: 'smartAccount';
    address: string;
    version: string;
    /** The version at which the object became shared. A `MoveAuthenticator` names it. */
    initialSharedVersion: string;
    authenticator: AuthenticatorRef;
    /** Whether the authenticator is the built-in one of the framework. */
    builtin: boolean;
    /** The key the built-in authenticator checks signatures against. */
    publicKey?: { scheme: number; rawBytes: Uint8Array };
    fields: AccountField[];
}

/** An address with no account object: its transactions carry a plain signature. */
export interface PlainAddressState {
    kind: 'plain';
    address: string;
}

export type AccountState = PlainAddressState | SmartAccountState;

const AUTHENTICATOR_FIELD = '0x2::account::AuthenticatorFunctionRefV1Key';
const PUBLIC_KEY_FIELD = '0x2::builtin_authenticator_functions::PublicKeyFieldName';
const FRAMEWORK_ID = '0x0000000000000000000000000000000000000000000000000000000000000002';

/** Reads the state of `address`. */
export async function readAccount(client: IotaClient, address: string): Promise<AccountState> {
    const object = await client.getObject({
        id: address,
        options: { showType: true, showOwner: true },
    });
    // No object has the address as its ID: the address was never claimed.
    if (!object.data || object.data.type !== '0x2::smart_account::SmartAccount') {
        return { kind: 'plain', address };
    }
    const owner = object.data.owner;
    if (!owner || typeof owner !== 'object' || !('Shared' in owner)) {
        throw new Error('a SmartAccount is a shared object');
    }

    const listed = await client.getDynamicFields({ parentId: address });
    const objects = await client.multiGetObjects({
        ids: listed.data.map((field) => field.objectId),
        options: { showContent: true },
    });
    // The value of a field, by the type of the field's name.
    const values = new Map<string, Record<string, unknown>>();
    listed.data.forEach((field, i) => {
        const content = objects[i].data?.content;
        if (content?.dataType === 'moveObject') {
            const value = (content.fields as { value?: { fields?: Record<string, unknown> } })
                .value;
            if (value?.fields) {
                values.set(field.name.type, value.fields);
            }
        }
    });

    const reference = values.get(AUTHENTICATOR_FIELD) as
        { package: string; module_name: string; function_name: string } | undefined;
    if (!reference) {
        throw new Error('the account has no authenticator function');
    }
    const authenticator = {
        package: reference.package,
        module: reference.module_name,
        function: reference.function_name,
    };

    const key = values.get(PUBLIC_KEY_FIELD) as
        { raw_bytes: number[]; scheme: { fields: { flag: number } } } | undefined;

    return {
        kind: 'smartAccount',
        address,
        version: object.data.version,
        initialSharedVersion: String(owner.Shared.initial_shared_version),
        authenticator,
        builtin:
            authenticator.package === FRAMEWORK_ID &&
            authenticator.module === 'builtin_authenticator_functions',
        publicKey: key && {
            scheme: key.scheme.fields.flag,
            rawBytes: Uint8Array.from(key.raw_bytes),
        },
        fields: listed.data.map((field) => ({
            nameType: field.name.type,
            valueType: field.objectType,
            objectId: field.objectId,
        })),
    };
}
