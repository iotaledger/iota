// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The stage rail, the account panel, and the stage that is open.

import type { ReactNode } from 'react';
import { useState } from 'react';

import type { Snapshot } from '../lib/session.js';
import { Account } from './Account.js';
import { useDemo } from './context.js';
import { Claim } from './steps/Claim.js';
import { Custom } from './steps/Custom.js';
import { Find } from './steps/Find.js';
import { Gas } from './steps/Gas.js';
import { Rotate } from './steps/Rotate.js';
import { Sign } from './steps/Sign.js';
import { Start } from './steps/Start.js';
import { Summary } from './steps/Summary.js';

const sent = (snapshot: Snapshot, action: string, auth?: string) =>
    snapshot.log.some((entry) => entry.action === action && (!auth || entry.auth === auth));

interface StageDefinition {
    title: string;
    /** Whether the stage's main action has been done, as far as the chain and the log tell. */
    done: (snapshot: Snapshot, asked: boolean) => boolean;
}

const STAGES: StageDefinition[] = [
    { title: 'Plain address', done: (s) => s.balance > 0n || s.account.kind === 'smartAccount' },
    { title: 'Claim', done: (s) => s.account.kind === 'smartAccount' },
    { title: 'Send', done: (s) => sent(s, 'transfer', 'builtin') },
    { title: 'Find by key', done: (_, asked) => asked },
    { title: 'Rotate key', done: (s) => sent(s, 'rotateKey') },
    { title: 'Custom auth', done: (s) => sent(s, 'toPassword') },
    { title: 'Cost', done: () => false },
    { title: 'Summary', done: () => false },
];

export function Guide() {
    const { snapshot } = useDemo();
    // Whether a lookup of stage 04 has been answered.
    const [asked, setAsked] = useState(false);
    // Opens at the first stage that is still to do.
    const [stage, setStage] = useState(() => {
        const next = STAGES.findIndex((definition) => !definition.done(snapshot, false));
        return next === -1 || next > 5 ? 0 : next;
    });

    const bodies: ReactNode[] = [
        <Start />,
        <Claim />,
        <Sign />,
        <Find onAnswered={() => setAsked(true)} />,
        <Rotate />,
        <Custom />,
        <Gas />,
        <Summary />,
    ];

    return (
        <>
            <nav className="stages-nav" aria-label="Stages">
                {STAGES.map((definition, index) => {
                    const state =
                        index === stage
                            ? 'current'
                            : definition.done(snapshot, asked)
                              ? 'done'
                              : '';
                    return (
                        <button
                            key={definition.title}
                            type="button"
                            className={`stage-tab ${state}`}
                            aria-current={index === stage ? 'step' : undefined}
                            onClick={() => setStage(index)}
                        >
                            <span className="bar" />
                            <span className="num">
                                0{index + 1}
                                <i />
                            </span>
                            <span className="name">{definition.title}</span>
                        </button>
                    );
                })}
            </nav>

            <div className="columns">
                <Account />
                <main className="stage">
                    {bodies[stage]}
                    <div className="stage-foot">
                        <button
                            type="button"
                            className="btn outline"
                            disabled={stage === 0}
                            onClick={() => setStage(stage - 1)}
                        >
                            ← Back
                        </button>
                        <button
                            type="button"
                            className="btn outline next"
                            disabled={stage === STAGES.length - 1}
                            onClick={() => setStage(stage + 1)}
                        >
                            {stage === STAGES.length - 1 ? 'Done' : STAGES[stage + 1].title} →
                        </button>
                    </div>
                </main>
            </div>
        </>
    );
}
