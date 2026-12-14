// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { toHex } from '@iota/bcs';

/** Nanos as IOTA, with up to `digits` decimals and no trailing zeros. */
export function iota(nanos: bigint | string, digits = 4): string {
    const value = Number(BigInt(nanos)) / 1e9;
    return value.toLocaleString('en-US', { maximumFractionDigits: digits });
}

/** The first and last characters of a long hex string. */
export function short(hex: string, head = 8, tail = 6): string {
    return hex.length <= head + tail + 3 ? hex : `${hex.slice(0, head)}…${hex.slice(-tail)}`;
}

export function hex(bytes: Uint8Array): string {
    return `0x${toHex(bytes)}`;
}
