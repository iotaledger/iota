// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { useRef, useState } from 'react';

import type { Lookup } from '../../lib/discovery.js';
import { explainError } from '../../lib/errors.js';
import { useDemo } from '../context.js';
import { short } from '../format.js';
import type { IconName } from '../icons.js';
import { Icon } from '../icons.js';
import { Points, StageHead } from '../parts.js';

type Api = Lookup['api'];

const APIS: { api: Api; icon: IconName }[] = [
    { api: 'JSON-RPC', icon: 'jsonrpc' },
    { api: 'GraphQL', icon: 'graphql' },
    { api: 'gRPC', icon: 'grpc' },
];

/** How long a request takes to travel down the wires and back, to match the animation. */
const TRAVEL_MS = 3000;

/** One wire from the wallet through an API to a node. */
interface Lane {
    /** Counts the requests sent, to restart the animation. */
    run: number;
    phase: 'idle' | 'asking' | 'answered';
    lookup?: Lookup;
    error?: string;
}

const idle = (): Record<Api, Lane> => ({
    'JSON-RPC': { run: 0, phase: 'idle' },
    GraphQL: { run: 0, phase: 'idle' },
    gRPC: { run: 0, phase: 'idle' },
});

export function Find({ onAnswered }: { onAnswered: () => void }) {
    const { session, snapshot } = useDemo();
    const { account, activeKey, keys, address } = snapshot;
    const [keyIndex, setKeyIndex] = useState(activeKey ?? keys.length - 1);
    const [lanes, setLanes] = useState(idle);
    // Changes when another key is picked, so that answers for the old key are dropped.
    const round = useRef(0);

    const update = (api: Api, change: Partial<Lane>) =>
        setLanes((current) => ({ ...current, [api]: { ...current[api], ...change } }));

    const ask = (apis: Api[]) => {
        const asked = round.current;
        for (const api of apis) {
            if (lanes[api].phase === 'asking') {
                continue;
            }
            update(api, {
                run: lanes[api].run + 1,
                phase: 'asking',
                lookup: undefined,
                error: undefined,
            });
            const answer = session.lookup(api, keyIndex).then(
                (lookup) => ({ lookup }),
                (error) => ({ error: explainError(error).summary }),
            );
            const travelled = new Promise((resolve) => setTimeout(resolve, TRAVEL_MS));
            // The answer is known early, and shows once its packet is back at the wallet.
            void answer.then((result) => asked === round.current && update(api, result));
            void Promise.all([answer, travelled]).then(() => {
                if (asked === round.current) {
                    update(api, { phase: 'answered' });
                    onAnswered();
                }
            });
        }
    };

    const pick = (index: number) => {
        round.current += 1;
        setKeyIndex(index);
        setLanes(idle());
    };

    const found = (lane: Lane) => lane.lookup?.accounts.includes(address) ?? false;
    const all = APIS.map(({ api }) => lanes[api]);
    const answered = all.filter((lane) => lane.phase === 'answered');
    const asking = all.some((lane) => lane.phase === 'asking');
    const walletAnswer = asking
        ? { text: 'asking…', tone: '' }
        : answered.some(found)
          ? { text: `→ ${short(address, 6, 4)}`, tone: 'found' }
          : answered.length > 0
            ? { text: '→ no account', tone: 'none' }
            : { text: '', tone: '' };

    const attached = account.kind === 'smartAccount' && account.builtin && activeKey !== null;

    return (
        <>
            <StageHead number={4} title="Find by key">
                Once keys can rotate, the address no longer follows from the key. So a wallet asks a
                node which accounts its key is attached to.
            </StageHead>

            <div>
                <div className="wallet-bar">
                    <div>
                        <Icon name="wallet" size={26} color="var(--lime)" />
                        {keys.map((key, index) => (
                            <button
                                key={key.publicKey}
                                type="button"
                                className={index === keyIndex ? 'pick on' : 'pick'}
                                aria-pressed={index === keyIndex}
                                title={`key hash ${key.keyId}`}
                                onClick={() => pick(index)}
                            >
                                <Icon name="key" size={14} />
                                Key {index + 1}
                            </button>
                        ))}
                    </div>
                    <div>
                        <span role="status" className={`wallet-answer ${walletAnswer.tone}`}>
                            {walletAnswer.text}
                        </span>
                        <button
                            type="button"
                            className="btn primary"
                            disabled={asking}
                            onClick={() => ask(APIS.map(({ api }) => api))}
                        >
                            <Icon name="search" size={20} />
                            Ask all three
                        </button>
                    </div>
                </div>

                <div className="grid-3">
                    {APIS.map(({ api, icon }) => {
                        const lane = lanes[api];
                        const hit = found(lane);
                        const tone = lane.phase !== 'answered' ? '' : hit ? 'found' : 'none';
                        const pill = lane.lookup
                            ? hit
                                ? short(address, 6, 4)
                                : 'none'
                            : lane.error
                              ? 'error'
                              : '…';
                        const result =
                            lane.phase === 'idle'
                                ? 'ask'
                                : lane.phase === 'asking'
                                  ? 'asking…'
                                  : hit
                                    ? short(address, 6, 4)
                                    : lane.error
                                      ? 'unreachable'
                                      : 'no account';
                        return (
                            <div className="lane" key={api}>
                                {/* The key restarts the animation for every request. */}
                                <div
                                    className="wire upper"
                                    aria-hidden="true"
                                    key={`upper-${lane.run}`}
                                >
                                    {lane.phase === 'asking' && (
                                        <>
                                            <div className="packet request">
                                                <Icon name="key" size={14} />
                                            </div>
                                            <div
                                                className={
                                                    hit ? 'packet answer found' : 'packet answer'
                                                }
                                            >
                                                {pill}
                                            </div>
                                        </>
                                    )}
                                </div>
                                <button
                                    type="button"
                                    className={`api-box ${tone}`}
                                    aria-label={`Ask through ${api}`}
                                    disabled={lane.phase === 'asking'}
                                    onClick={() => ask([api])}
                                >
                                    <Icon name={icon} size={28} color="var(--lime)" />
                                    <strong>{api}</strong>
                                    <small>{result}</small>
                                </button>
                                <div
                                    className="wire lower"
                                    aria-hidden="true"
                                    key={`lower-${lane.run}`}
                                >
                                    {lane.phase === 'asking' && (
                                        <>
                                            <div className="packet request">
                                                <Icon name="key" size={14} />
                                            </div>
                                            <div
                                                className={
                                                    hit ? 'packet answer found' : 'packet answer'
                                                }
                                            >
                                                {pill}
                                            </div>
                                        </>
                                    )}
                                </div>
                                <div
                                    role="img"
                                    aria-label="A full node"
                                    className={`node-box ${lane.phase === 'asking' ? 'asking' : tone}`}
                                    key={`node-${lane.run}`}
                                >
                                    <Icon name="node" size={30} />
                                </div>
                            </div>
                        );
                    })}
                </div>

                <div className={attached ? 'index-row found' : 'index-row'}>
                    <Icon name="db" size={16} />
                    <span>
                        {attached
                            ? `Key ${activeKey + 1} → ${short(address, 6, 4)}`
                            : 'no account holds a key of this wallet'}
                    </span>
                </div>
            </div>

            <Points
                items={[
                    {
                        icon: 'search',
                        title: 'Three ways to ask',
                        text: 'JSON-RPC and GraphQL take a hash of the key. gRPC takes the key itself, and goes through a small relay here, since a browser cannot call gRPC.',
                    },
                    {
                        icon: 'shield',
                        title: 'Why the answer can be trusted',
                        text: 'A key is attached only with its own signature: on the claim, or on a key proof. Nobody can add your key to their account, so every account in the answer is one your key agreed to.',
                    },
                ]}
            />

            {answered.length > 0 && (
                <details className="raw">
                    <summary>Requests and responses</summary>
                    {APIS.map(({ api }) => {
                        const lane = lanes[api];
                        if (lane.phase !== 'answered') {
                            return null;
                        }
                        return (
                            <div key={api}>
                                <span className="lab">
                                    {api}
                                    {lane.lookup && ` · ${lane.lookup.endpoint}`}
                                </span>
                                {lane.lookup ? (
                                    <>
                                        <pre>{lane.lookup.request}</pre>
                                        <pre>{lane.lookup.response}</pre>
                                    </>
                                ) : (
                                    <pre>{lane.error}</pre>
                                )}
                            </div>
                        );
                    })}
                </details>
            )}
        </>
    );
}
