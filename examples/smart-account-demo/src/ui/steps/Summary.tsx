// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { useDemo } from '../context.js';
import { short } from '../format.js';
import type { IconName } from '../icons.js';
import { Arrow, Icon } from '../icons.js';
import { StageHead } from '../parts.js';

const FACTS: { icon: IconName; title: string; text: string }[] = [
    {
        icon: 'pin',
        title: 'The address never changes',
        text: 'It is the ID of the account object, not a hash of a key.',
    },
    {
        icon: 'swap',
        title: 'Keys and rules are replaceable',
        text: 'Both are fields of the object. The account changes them itself.',
    },
    {
        icon: 'code',
        title: 'A Move function decides',
        text: 'Built-in for the standard signature schemes, or one you publish.',
    },
    {
        icon: 'once',
        title: 'Claim once, coins stay',
        text: 'One transaction signed by your key. Nothing has to be moved.',
    },
    {
        icon: 'search',
        title: 'Find accounts by key',
        text: 'Over JSON-RPC, GraphQL or gRPC. A key is only attached with its own signature.',
    },
    {
        icon: 'equals',
        title: 'Same gas as before',
        text: 'The same transfer costs the same, whichever way it is signed.',
    },
];

function Era({
    label,
    icon,
    title,
    text,
    tone,
}: {
    label: string;
    icon: IconName;
    title: string;
    text: string;
    tone: string;
}) {
    return (
        <div className={`tile ${tone}`}>
            <span className="lab" style={{ color: 'inherit' }}>
                {label}
            </span>
            <Icon name={icon} size={32} />
            <span className="tile-title" style={{ color: 'var(--text)' }}>
                {title}
            </span>
            <span className="tile-text">{text}</span>
        </div>
    );
}

export function Summary() {
    const { snapshot } = useDemo();
    return (
        <>
            <StageHead number={8} title="What to remember">
                A SmartAccount is an ordinary address whose way of signing in can change.
            </StageHead>

            <div className="group">
                <div className="address-bar">
                    <span>
                        <Icon name="pin" size={20} color="var(--lime)" />
                        {short(snapshot.address, 6, 4)}
                    </span>
                    <span className="lab lime">always the same</span>
                </div>
                <div className="flow">
                    <Era
                        label="Today"
                        icon="key"
                        title="A key you already have"
                        text="Ed25519, Secp256k1, Secp256r1, MultiSig or a passkey."
                        tone=""
                    />
                    <Arrow />
                    <Era
                        label="Any time"
                        icon="swap"
                        title="Another key, or your own rules"
                        text="Rotate the key, or switch to any published authenticator."
                        tone=""
                    />
                    <Arrow />
                    <Era
                        label="Later"
                        icon="atom"
                        title="Post-quantum signatures"
                        text="A new scheme arrives as an authenticator you rotate to."
                        tone="lime dashed"
                    />
                </div>
            </div>

            <div className="facts">
                {FACTS.map((fact) => (
                    <div className="fact" key={fact.title}>
                        <Icon name={fact.icon} size={28} color="var(--lime)" />
                        <strong>{fact.title}</strong>
                        <span>{fact.text}</span>
                    </div>
                ))}
            </div>

            <div className="callout">
                <Icon name="atom" size={30} color="var(--lime)" />
                <span>
                    When a post-quantum signature scheme is needed, it is published as an
                    authenticator and the account rotates to it, as in stage 06. Same address, same
                    coins, no migration to a new address.
                </span>
            </div>
        </>
    );
}
