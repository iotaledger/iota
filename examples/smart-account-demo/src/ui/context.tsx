// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { createContext, useCallback, useContext, useState } from 'react';

import { explainError } from '../lib/errors.js';
import type { Session, Snapshot } from '../lib/session.js';

export interface Demo {
    session: Session;
    snapshot: Snapshot;
    /** Reads the wallet's state from the network again. */
    refresh: () => Promise<void>;
}

export const DemoContext = createContext<Demo | null>(null);

export function useDemo(): Demo {
    const demo = useContext(DemoContext);
    if (!demo) {
        throw new Error('no demo in context');
    }
    return demo;
}

/** How an action ended, in one sentence. */
export interface Outcome {
    kind: 'ok' | 'refused';
    text: string;
    /** The error as the node wrote it. */
    raw?: string;
    /** When the action ended, to tell which outcome is the latest. */
    at: number;
}

export interface ActionState {
    run: () => Promise<void>;
    pending: boolean;
    outcome: Outcome | null;
}

/**
 * Runs one action of the wallet and keeps how it ended. `ok` writes the sentence shown when
 * it succeeds; a failure is explained from the node's error.
 */
export function useAction<T>(action: () => Promise<T>, ok: (result: T) => string): ActionState {
    const { refresh } = useDemo();
    const [pending, setPending] = useState(false);
    const [outcome, setOutcome] = useState<Outcome | null>(null);

    const run = useCallback(async () => {
        setPending(true);
        setOutcome(null);
        try {
            const result = await action();
            setOutcome({ kind: 'ok', text: ok(result), at: Date.now() });
        } catch (caught) {
            const explained = explainError(caught);
            setOutcome({
                kind: 'refused',
                text: explained.summary,
                raw: explained.raw,
                at: Date.now(),
            });
        } finally {
            setPending(false);
            await refresh();
        }
    }, [action, ok, refresh]);

    return { run, pending, outcome };
}
