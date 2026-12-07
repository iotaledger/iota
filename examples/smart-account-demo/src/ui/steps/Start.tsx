// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { inspectSignature } from '../../lib/authenticate.js';
import { useAction, useDemo } from '../context.js';
import { DEMO_AMOUNT, DEMO_RECIPIENT } from '../demo.js';
import { iota, short } from '../format.js';
import { Arrow, Icon } from '../icons.js';
import { ActionButton, OutcomeLine, Points, StageHead, Strip, Tile } from '../parts.js';

export function Start() {
    const { session, snapshot } = useDemo();
    const claimed = snapshot.account.kind === 'smartAccount';
    const faucetWebsite = session.faucetWebsite();

    const fund = useAction(
        () => session.requestFunds(),
        () => 'Test funds arrived from the faucet.',
    );
    const send = useAction(
        () => session.send(DEMO_RECIPIENT, DEMO_AMOUNT),
        (sent) => `Sent with a plain signature. Gas ${iota(sent.gas.net, 9)} IOTA.`,
    );

    const lastPlain = snapshot.log.find(
        (entry) => entry.action === 'transfer' && entry.auth === 'plain',
    );
    const anatomy = lastPlain && inspectSignature(lastPlain.signature);

    return (
        <>
            <StageHead number={1} title="Plain address">
                One key, one address, one signature. This is how every IOTA address works today.
            </StageHead>

            <div className="flow">
                <Tile icon="key" title="Key 1" sub="Ed25519" tone="lime" />
                <Arrow />
                <Tile icon="hash" title="Hash" />
                <Arrow />
                <Tile icon="hex" title="Address" sub={short(snapshot.address, 6, 4)} />
            </div>

            {anatomy?.kind === 'plain' && (
                <div className="group">
                    <span className="lab">
                        Signature field · SimpleSignature · {anatomy.bytes.length} bytes
                    </span>
                    <Strip parts={anatomy} />
                </div>
            )}

            <div className="actions">
                {!claimed && snapshot.balance === 0n && faucetWebsite && (
                    <>
                        <a
                            className="btn primary"
                            href={faucetWebsite}
                            target="_blank"
                            rel="noreferrer"
                        >
                            <Icon name="coins" size={20} />
                            Get test funds ↗
                        </a>
                        <span className="hint">
                            The faucet opens with your address. The balance updates by itself.
                        </span>
                    </>
                )}
                {!claimed && snapshot.balance === 0n && !faucetWebsite && (
                    <ActionButton action={fund} icon="coins">
                        Get test funds
                    </ActionButton>
                )}
                {!claimed && snapshot.balance > 0n && (
                    <ActionButton action={send} icon="plane">
                        Send 0.1 IOTA
                    </ActionButton>
                )}
                {claimed && <span className="hint">Claimed. This is a SmartAccount now.</span>}
            </div>

            <Points
                items={[
                    {
                        icon: 'hash',
                        title: 'The address comes from the key',
                        text: 'It is a hash of the public key. Change the key and you get another address, so the two are tied together for good.',
                    },
                    {
                        icon: 'shield',
                        title: 'The protocol checks the signature',
                        text: 'The node hashes the key, compares the result with the sender, and verifies the signature. The rule is fixed and the same for everyone.',
                    },
                ]}
            />
            <OutcomeLine actions={[fund, send]} />
        </>
    );
}
