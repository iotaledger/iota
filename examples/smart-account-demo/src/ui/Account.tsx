// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The account panel: what the wallet's address is on chain right now.

import { useDemo } from './context.js';
import { iota } from './format.js';
import { Icon } from './icons.js';
import { ExplorerLink, Mono } from './parts.js';

export function Account() {
    const { snapshot } = useDemo();
    const { account, activeKey, keys } = snapshot;
    const smart = account.kind === 'smartAccount';
    const builtin = smart && account.builtin;

    const rule = !smart ? 'Protocol' : builtin ? 'Built-in' : 'Password';
    const keySlot = !smart
        ? 'Key 1'
        : !builtin
          ? 'none'
          : activeKey === null
            ? 'not in this wallet'
            : `Key ${activeKey + 1}`;
    const keyStatus = (index: number) => {
        if (!smart) {
            return index === 0 ? 'derives address' : 'unused';
        }
        if (!builtin) {
            return 'detached';
        }
        return index === activeKey ? 'attached' : 'rotated out';
    };

    return (
        <aside className="account" aria-label="Account">
            <section className="card">
                <div className="account-head">
                    <span className="lab">Account</span>
                    <span className={smart ? 'account-type smart' : 'account-type'}>
                        <i />
                        {smart ? 'SmartAccount' : 'Plain address'}
                    </span>
                </div>

                <div className="account-id">
                    <div className={smart ? 'account-hex smart' : 'account-hex'}>
                        <Icon name={smart ? 'object' : 'hex'} size={36} />
                    </div>
                    <div>
                        <div className="balance">
                            {iota(snapshot.balance)} <span>IOTA</span>
                        </div>
                        <div className="address">
                            <Icon name="pin" size={14} />
                            <Mono value={snapshot.address} />
                            <ExplorerLink kind="address" id={snapshot.address}>
                                ↗
                            </ExplorerLink>
                        </div>
                    </div>
                </div>

                <div className={smart ? 'slots smart' : 'slots'}>
                    <div className="slot">
                        <Icon name="shield" size={22} color="var(--lime)" />
                        <span className="lab">Sign-in rule</span>
                        <strong>{rule}</strong>
                    </div>
                    <div className="slot">
                        <Icon name="key" size={22} color="var(--lime)" />
                        <span className="lab">Key</span>
                        <strong>{keySlot}</strong>
                    </div>
                </div>

                <div className="group">
                    <span className="lab">Wallet keys</span>
                    <div className="keys">
                        {keys.map((key, index) => {
                            const on = builtin ? index === activeKey : !smart && index === 0;
                            return (
                                <span
                                    key={key.publicKey}
                                    className={on ? 'key-chip on' : 'key-chip'}
                                    title={`0x${key.publicKey}`}
                                >
                                    <Icon name="key" size={16} />
                                    <b>Key {index + 1}</b>
                                    <small>{keyStatus(index)}</small>
                                </span>
                            );
                        })}
                    </div>
                </div>
            </section>

            <section className="card">
                <span className="lab">Activity</span>
                <div className="group">
                    {snapshot.log.length === 0 && <span className="hint">Nothing sent yet</span>}
                    {snapshot.log.slice(0, 6).map((entry) => (
                        <div className="activity-row" key={entry.digest}>
                            <ExplorerLink kind="txblock" id={entry.digest}>
                                <Icon name="plane" size={16} color="var(--muted)" />
                                {entry.title}
                            </ExplorerLink>
                            <span>{iota(entry.gas.net, 7)}</span>
                        </div>
                    ))}
                </div>
            </section>
        </aside>
    );
}
