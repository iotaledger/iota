// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Building blocks shared by the account panel and the stages.

import type { ReactNode } from 'react';
import { useState } from 'react';

import type { SimpleSignatureParts } from '../lib/authenticate.js';
import { explorerLink } from '../lib/config.js';
import type { ActionState } from './context.js';
import { useDemo } from './context.js';
import { hex, short } from './format.js';
import type { IconName } from './icons.js';
import { Icon } from './icons.js';

/** A value in monospace that copies itself when clicked. */
export function Mono({
    value,
    head = 6,
    tail = 4,
}: {
    value: string;
    head?: number;
    tail?: number;
}) {
    const [copied, setCopied] = useState(false);
    return (
        <button
            type="button"
            className="copy"
            title={copied ? 'Copied' : `${value} · click to copy`}
            onClick={() => {
                void navigator.clipboard.writeText(value);
                setCopied(true);
                setTimeout(() => setCopied(false), 1200);
            }}
        >
            {copied ? 'copied' : short(value, head, tail)}
        </button>
    );
}

export function ExplorerLink({
    kind,
    id,
    children,
}: {
    kind: 'txblock' | 'object' | 'address';
    id: string;
    children: ReactNode;
}) {
    const { session } = useDemo();
    const href = explorerLink(session.network, kind, id);
    if (!href) {
        return <>{children}</>;
    }
    return (
        <a href={href} target="_blank" rel="noreferrer">
            {children}
        </a>
    );
}

/** The number, title and opening sentences of a stage. */
export function StageHead({
    number,
    title,
    children,
}: {
    number: number;
    title: string;
    children: ReactNode;
}) {
    return (
        <div className="stage-head">
            <span className="lab lime">Stage 0{number} / 08</span>
            <h1>{title}</h1>
            <p>{children}</p>
        </div>
    );
}

/** A box of a flow: an icon, a title, and at most a line or two under it. */
export function Tile({
    icon,
    title,
    sub,
    tone = '',
    children,
}: {
    icon: IconName;
    title: string;
    sub?: ReactNode;
    /** `lime`, `dashed`, `off`, `low`, or several of them. */
    tone?: string;
    children?: ReactNode;
}) {
    return (
        <div className={`tile ${tone}`}>
            <Icon name={icon} size={32} />
            <span className="tile-title">{title}</span>
            {sub && <span className="tile-sub">{sub}</span>}
            {children}
        </div>
    );
}

export function Chiplet({ icon, children }: { icon: IconName; children: ReactNode }) {
    return (
        <span className="chiplet">
            <Icon name={icon} size={16} />
            {children}
        </span>
    );
}

/**
 * A plain signature as three blocks: flag, signature, public key. With `parts`, each block
 * shows its real bytes on hover.
 */
export function Strip({ parts }: { parts?: SimpleSignatureParts }) {
    return (
        <div className="strip">
            <div className="flag" title={parts && `flag ${hex(Uint8Array.of(parts.flag))}`}>
                <Icon name="flag" size={18} />1
            </div>
            <div className="sig" title={parts && `signature ${hex(parts.signature)}`}>
                <Icon name="pen" size={18} />
                64 bytes
            </div>
            <div className="pk" title={parts && `public key ${hex(parts.publicKey)}`}>
                <Icon name="key" size={18} />
                32
            </div>
        </div>
    );
}

/** A row of short explanations, each with an icon and a title. */
export function Points({
    items,
}: {
    items: { icon: IconName; title: string; text: string; warn?: boolean }[];
}) {
    return (
        <div className="points">
            {items.map((item) => (
                <div className="point" key={item.title}>
                    <strong>
                        <Icon
                            name={item.icon}
                            size={22}
                            color={item.warn ? 'var(--orange)' : 'var(--lime)'}
                        />
                        {item.title}
                    </strong>
                    <span>{item.text}</span>
                </div>
            ))}
        </div>
    );
}

/** A button that runs an action of the wallet. */
export function ActionButton({
    action,
    icon,
    children,
    disabled,
    kind = 'primary',
}: {
    action: ActionState;
    icon: IconName;
    children: ReactNode;
    disabled?: boolean;
    kind?: 'primary' | 'probe' | 'outline';
}) {
    return (
        <button
            type="button"
            className={`btn ${kind}`}
            disabled={disabled || action.pending}
            onClick={() => void action.run()}
        >
            <Icon name={icon} size={kind === 'primary' ? 20 : 18} />
            {action.pending ? 'Working…' : children}
        </button>
    );
}

/** How the latest of `actions` ended. Nothing while one is running, or before any has ended. */
export function OutcomeLine({ actions }: { actions: ActionState[] }) {
    if (actions.some((action) => action.pending)) {
        return null;
    }
    const outcome = actions
        .map((action) => action.outcome)
        .filter((candidate) => candidate !== null)
        .sort((a, b) => b.at - a.at)[0];
    if (!outcome) {
        return null;
    }
    return (
        <div role="status" className={`outcome ${outcome.kind}`}>
            <Icon
                name={outcome.kind === 'ok' ? 'check' : 'cross'}
                size={22}
                color={outcome.kind === 'ok' ? 'var(--lime)' : 'var(--orange)'}
            />
            <div>
                <span>{outcome.text}</span>
                {outcome.raw && outcome.raw !== outcome.text && (
                    <details>
                        <summary>What the node answered</summary>
                        <pre>{outcome.raw}</pre>
                    </details>
                )}
            </div>
        </div>
    );
}
