// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { toHex } from '@iota/bcs';
import { useState } from 'react';

import source from '../../../move/password_authenticator/sources/password_authenticator.move?raw';
import type { ActionState } from '../context.js';
import { useAction, useDemo } from '../context.js';
import { DEMO_AMOUNT, DEMO_RECIPIENT } from '../demo.js';
import type { IconName } from '../icons.js';
import { Icon } from '../icons.js';
import { ActionButton, OutcomeLine, Points, StageHead } from '../parts.js';

// The authenticator function, cut out of the package's source.
const AUTHENTICATE = source.slice(source.indexOf('#[authenticator]')).trim();

/**
 * A new password for each wallet. Everyone who sees one transaction of the account learns
 * it, so a fixed default would let anyone send from every demo account.
 */
function randomPassword(): string {
    return toHex(crypto.getRandomValues(new Uint8Array(8)));
}

interface Step {
    label: string;
    icon: IconName;
    action: ActionState;
    /** Whether the step has been done. */
    done: boolean;
    /** Whether the step can be done now. */
    ready: boolean;
}

export function Custom() {
    const { session, snapshot } = useDemo();
    const { account, deployment } = snapshot;
    const claimed = account.kind === 'smartAccount';
    const builtin = claimed && account.builtin;
    const onPassword = claimed && !account.builtin;
    const [password, setPassword] = useState(() => snapshot.password ?? randomPassword());
    const sent = (action: string, auth?: string) =>
        snapshot.log.some((entry) => entry.action === action && (!auth || entry.auth === auth));

    const publish = useAction(
        () => session.publishAuthenticator(),
        () => 'Published. Any account can now switch to this authenticator.',
    );
    const toPassword = useAction(
        () => session.switchToPassword(password),
        () => 'Switched. The key is detached, and the password unlocks the account.',
    );
    const send = useAction(
        () => session.send(DEMO_RECIPIENT, DEMO_AMOUNT, { password }),
        () => 'Sent. No key signed this transaction.',
    );
    const toKey = useAction(
        () => session.switchToKey(password),
        () => 'Back on the built-in authenticator. The key signed a proof first, as in a rotation.',
    );
    const sendWrong = useAction(
        () =>
            session.send(DEMO_RECIPIENT, DEMO_AMOUNT, {
                authentication: {
                    kind: 'password',
                    password: `${password}?`,
                    account: snapshot.address,
                },
            }),
        () => 'The node accepted a wrong password.',
    );

    const steps: Step[] = [
        {
            label: 'Publish',
            icon: 'upload',
            action: publish,
            done: deployment !== null,
            ready: builtin && !deployment,
        },
        {
            label: 'Switch',
            icon: 'swap',
            action: toPassword,
            done: sent('toPassword'),
            ready: builtin && deployment !== null && password !== '',
        },
        {
            label: 'Send',
            icon: 'plane',
            action: send,
            done: sent('transfer', 'password'),
            ready: onPassword,
        },
        {
            label: 'Back to a key',
            icon: 'key',
            action: toKey,
            done: sent('toBuiltin') && builtin,
            ready: onPassword,
        },
    ];
    const busy = steps.some((step) => step.action.pending) || sendWrong.pending;

    return (
        <>
            <StageHead number={6} title="Your own authenticator">
                The sign-in rule is a reference to a Move function, stored on the account. Anyone
                can publish one, and any account can switch to it.
            </StageHead>

            <div className="flow">
                <div className={`tile ${builtin ? 'lime' : 'off'}`}>
                    <Icon name="shield" size={32} />
                    <span className="tile-title">Built-in</span>
                    <span className="tile-sub">checks a signature</span>
                    <span className="lab" style={{ color: 'inherit' }}>
                        {builtin ? 'in use' : 'not in use'}
                    </span>
                </div>
                <Icon name="swap" size={28} color="var(--wire)" />
                <div className={`tile ${onPassword ? 'lime' : deployment ? 'off' : 'dashed'}`}>
                    <Icon name="password" size={32} />
                    <span className="tile-title">Password</span>
                    <span className="tile-sub">checks a password</span>
                    <span className="lab" style={{ color: 'inherit' }}>
                        {onPassword ? 'in use' : deployment ? 'published' : 'not published'}
                    </span>
                </div>
            </div>

            <div className="steps">
                {steps.map((step, index) => (
                    <button
                        key={step.label}
                        type="button"
                        className={`step ${step.ready ? 'ready' : step.done ? 'done' : ''}`}
                        disabled={!step.ready || busy}
                        onClick={() => void step.action.run()}
                    >
                        <span>
                            {step.done ? '✓ ' : ''}0{index + 1}
                            <Icon name={step.icon} size={22} />
                        </span>
                        <strong>{step.action.pending ? 'Working…' : step.label}</strong>
                    </button>
                ))}
            </div>

            <div className="actions" style={{ alignItems: 'flex-end' }}>
                {(builtin || onPassword) && deployment && (
                    <label className="field lab">
                        Password
                        <input
                            value={password}
                            onChange={(event) => setPassword(event.target.value)}
                        />
                    </label>
                )}
                {onPassword && (
                    <ActionButton action={sendWrong} icon="cross" kind="probe" disabled={busy}>
                        Try: wrong password
                    </ActionButton>
                )}
                {sendWrong.pending && (
                    <span className="hint">
                        The node retries for about 30 seconds before it refuses.
                    </span>
                )}
                {!claimed && <span className="hint">Claim the address in stage 02 first.</span>}
            </div>

            <pre>{AUTHENTICATE}</pre>

            <Points
                items={[
                    {
                        icon: 'code',
                        title: 'How the switch works',
                        text: 'One transaction stores the password hash on the account and points it at this function. The framework hands out the reference only after checking that the function is an authenticator for a SmartAccount. The key is detached.',
                    },
                    {
                        icon: 'warn',
                        title: 'Hello-world only',
                        text: 'The password travels in clear inside the transaction, so anyone who sees one transaction can take over the account. Do not protect funds this way.',
                        warn: true,
                    },
                ]}
            />
            <OutcomeLine actions={[publish, toPassword, send, toKey, sendWrong]} />
        </>
    );
}
