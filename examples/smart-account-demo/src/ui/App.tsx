// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { useCallback, useEffect, useMemo, useState } from 'react';

import { DEVNET, NETWORKS } from '../lib/config.js';
import compiled from '../lib/generated/password_authenticator.json';
import type { Snapshot } from '../lib/session.js';
import { Session } from '../lib/session.js';
import { DemoContext } from './context.js';
import { Guide } from './Guide.js';
import { Icon } from './icons.js';

function networkFromUrl() {
    const name = new URLSearchParams(window.location.search).get('network');
    return (name && NETWORKS[name]) || DEVNET;
}

export function App() {
    const network = useMemo(networkFromUrl, []);
    const session = useMemo(() => new Session(network, window.localStorage, compiled), [network]);
    const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
    const [loadError, setLoadError] = useState<string | null>(null);
    // Counts the times the wallet started over, to reset what the stages remember.
    const [generation, setGeneration] = useState(0);

    const refresh = useCallback(async () => {
        try {
            setSnapshot(await session.snapshot());
            setLoadError(null);
        } catch (error) {
            setLoadError((error as Error).message);
        }
    }, [session]);

    useEffect(() => {
        void refresh();
        // Picks up funds that arrive from the faucet.
        const timer = setInterval(() => {
            if (!document.hidden) {
                void refresh();
            }
        }, 5000);
        return () => clearInterval(timer);
    }, [refresh]);

    const startOver = () => {
        if (window.confirm('Forget this wallet and its keys, and start over with a new address?')) {
            session.reset();
            setGeneration((count) => count + 1);
            void refresh();
        }
    };

    return (
        <div className="page">
            <header className="top">
                <div className="brand">
                    <Icon name="object" color="var(--lime)" />
                    <div>
                        SmartAccount <span>/ interactive demo</span>
                    </div>
                </div>
                <nav>
                    {Object.values(NETWORKS).map((other) => (
                        <a
                            key={other.name}
                            className={other.name === network.name ? 'chip current' : 'chip'}
                            href={`?network=${other.name}`}
                        >
                            {other.name}
                        </a>
                    ))}
                    <button type="button" className="btn ghost" onClick={startOver}>
                        Start over
                    </button>
                </nav>
            </header>

            {!snapshot && !loadError && <p className="hint">Reading the network…</p>}
            {loadError && !snapshot && (
                <p className="load-error">
                    Could not reach {network.name} at {network.jsonRpcUrl}: {loadError}
                </p>
            )}
            {snapshot && (
                <DemoContext.Provider value={{ session, snapshot, refresh }}>
                    <Guide key={generation} />
                </DemoContext.Provider>
            )}
        </div>
    );
}
