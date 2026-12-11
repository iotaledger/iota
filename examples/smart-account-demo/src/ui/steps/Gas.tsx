// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import type { Authentication } from '../../lib/authenticate.js';
import type { Action, LogEntry } from '../../lib/session.js';
import { useDemo } from '../context.js';
import { iota } from '../format.js';
import type { IconName } from '../icons.js';
import { Icon } from '../icons.js';
import { Points, StageHead } from '../parts.js';

const WAYS: { auth: Authentication['kind']; label: string; icon: IconName }[] = [
    { auth: 'plain', label: 'Plain signature', icon: 'pen' },
    { auth: 'builtin', label: 'Built-in', icon: 'shield' },
    { auth: 'password', label: 'Password', icon: 'password' },
];

const ONCE: { action: Action; label: string }[] = [
    { action: 'claim', label: 'Claim' },
    { action: 'rotateKey', label: 'Rotate key' },
    { action: 'toPassword', label: 'To password' },
    { action: 'toBuiltin', label: 'Back to a key' },
];

const paid = (entry: LogEntry | undefined) => (entry ? Number(entry.gas.net) : 0);
/** A length for a chart, as a share of the longest. Never below zero. */
const share = (value: number, longest: number) =>
    `${longest > 0 ? Math.max(0, (value / longest) * 100) : 0}%`;

export function Gas() {
    const { snapshot } = useDemo();
    const transfers = snapshot.log.filter((entry) => entry.action === 'transfer');
    // The latest transfer of each way to authenticate, and the latest of each one-time action.
    const columns = WAYS.map((way) => ({
        ...way,
        entry: transfers.find((entry) => entry.auth === way.auth),
    }));
    const rows = ONCE.map((once) => ({
        ...once,
        entry: snapshot.log.find((entry) => entry.action === once.action),
    }));
    const tallest = Math.max(...columns.map((column) => paid(column.entry)));
    const longest = Math.max(...rows.map((row) => paid(row.entry)));

    const sent = columns.filter((column) => column.entry);
    const samePrice =
        sent.length > 1 && sent.every((column) => column.entry!.gas.net === sent[0].entry!.gas.net);

    return (
        <>
            <StageHead number={7} title="What it costs">
                The same transfer, signed three ways. Gas in IOTA, as this wallet paid it.
            </StageHead>

            <div className="columns-chart">
                {columns.map((column) => (
                    <div className={column.entry ? 'column sent' : 'column'} key={column.auth}>
                        <span className="value">
                            {column.entry ? iota(column.entry.gas.net, 9) : '—'}
                        </span>
                        <div className="well">
                            <div style={{ height: share(paid(column.entry), tallest) }} />
                        </div>
                        <Icon name={column.icon} />
                        <span>{column.label}</span>
                    </div>
                ))}
            </div>

            <div className="bars">
                <span className="lab">One-time transactions · IOTA</span>
                {rows.map((row) => (
                    <div className={row.entry ? 'bar-row sent' : 'bar-row'} key={row.action}>
                        <span>{row.label}</span>
                        <div className="well">
                            <div style={{ width: share(paid(row.entry), longest) }} />
                        </div>
                        <span>{row.entry ? iota(row.entry.gas.net, 9) : '—'}</span>
                    </div>
                ))}
            </div>

            <Points
                items={[
                    {
                        icon: 'equals',
                        title: samePrice ? 'Same price' : 'What to expect',
                        text: 'Computation is charged in steps of 1,000 gas units. An authenticator call is small enough to stay in the first step together with the transfer, so the same transfer costs the same.',
                    },
                    {
                        icon: 'coins',
                        title: 'One-time costs are mostly storage',
                        text: 'They pay for the objects they create, and that part is refunded when the objects are deleted.',
                    },
                ]}
            />
        </>
    );
}
