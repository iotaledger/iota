// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Turns the errors a node answers with into one sentence each.

export interface Explained {
    /** One sentence saying why the node refused the transaction. */
    summary: string;
    /** The error as the node wrote it. */
    raw: string;
}

/** Explains why a node refused a transaction, or why it failed. */
export function explainError(error: unknown): Explained {
    const raw = error instanceof Error ? error.message : String(error);

    if (raw.includes('must sign with a MoveAuthenticator')) {
        return {
            summary:
                'Refused: the address is a SmartAccount now, so a plain signature no longer speaks for it.',
            raw,
        };
    }
    if (raw.includes('already explicit')) {
        return { summary: 'Refused: the address has already been claimed.', raw };
    }
    if (raw.includes('Move authentication failed')) {
        if (raw.includes('::password_authenticator::authenticate')) {
            return {
                summary: raw.includes('cannot be deserialized')
                    ? 'Refused: the password authenticator expects a password, not a signature.'
                    : 'Refused: the password authenticator aborted. The password is wrong.',
                raw,
            };
        }
        if (raw.includes('::builtin_authenticator_functions::builtin_authenticator_v1')) {
            return {
                summary:
                    'Refused: the built-in authenticator aborted. The signature is not by the key attached to the account.',
                raw,
            };
        }
        if (raw.includes('cannot be deserialized')) {
            return {
                summary:
                    "Refused: the argument does not have the type the account's authenticator function expects.",
                raw,
            };
        }
        return { summary: "Refused: the account's authenticator function aborted.", raw };
    }
    if (raw.includes('InsufficientCoinBalance') || raw.includes('GasBalanceTooLow')) {
        return { summary: 'The account does not have enough IOTA for this.', raw };
    }
    const lines = raw.split('\n').filter((line) => line.trim());
    return { summary: lines[lines.length - 1] ?? 'The transaction failed.', raw };
}
