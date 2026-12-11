// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { inspectSignature } from '../../lib/authenticate.js';
import { useAction, useDemo } from '../context.js';
import { DEMO_AMOUNT, DEMO_RECIPIENT } from '../demo.js';
import { iota, short } from '../format.js';
import { Arrow, Icon } from '../icons.js';
import { ActionButton, Chiplet, OutcomeLine, Points, StageHead, Strip, Tile } from '../parts.js';

export function Sign() {
    const { session, snapshot } = useDemo();
    const { account } = snapshot;
    const ready = account.kind === 'smartAccount' && account.builtin;

    const transfers = snapshot.log.filter((entry) => entry.action === 'transfer');
    const plain = transfers.find((entry) => entry.auth === 'plain');
    const builtin = transfers.find((entry) => entry.auth === 'builtin');
    const before = plain && inspectSignature(plain.signature);
    const now = builtin && inspectSignature(builtin.signature);

    const send = useAction(
        () => session.send(DEMO_RECIPIENT, DEMO_AMOUNT),
        (sent) =>
            plain && plain.gas.net === String(sent.gas.net)
                ? `Sent. Gas ${iota(sent.gas.net, 9)} IOTA, the same as before the claim.`
                : `Sent. Gas ${iota(sent.gas.net, 9)} IOTA.`,
    );

    return (
        <>
            <StageHead number={3} title="Send as a SmartAccount">
                The wallet signs the same bytes with the same key. Only the envelope around the
                signature changes.
            </StageHead>

            <div className="group">
                <div className="field-title">
                    <Icon name="plane" size={20} />
                    <strong>The signature field of the transaction</strong>
                    <span className="hint">holds one variant or the other</span>
                </div>
                <div className="variants">
                    <div>
                        <span className="lab">Before · plain address</span>
                        <div className="variant">
                            <div className="variant-head">
                                <strong>
                                    <Icon name="pen" size={22} />
                                    SimpleSignature
                                </strong>
                                <span className="tag plain">signature variant</span>
                            </div>
                            <Strip parts={before?.kind === 'plain' ? before : undefined} />
                        </div>
                    </div>
                    <div>
                        <span className="lab lime">Now · SmartAccount</span>
                        <div className="variant lime">
                            <div className="variant-head">
                                <strong>
                                    <Icon name="envelope" size={22} color="var(--lime)" />
                                    MoveAuthenticator
                                </strong>
                                <span className="tag plain">signature variant</span>
                            </div>
                            <div>
                                <Chiplet icon="object">
                                    account {short(snapshot.address, 6, 4)}
                                </Chiplet>
                            </div>
                            <Strip
                                parts={
                                    now?.kind === 'moveAuthenticator'
                                        ? now.innerSignature
                                        : undefined
                                }
                            />
                        </div>
                    </div>
                </div>
            </div>

            <div className="flow">
                <Tile icon="node" title="Node" sub="loads the account" />
                <Arrow />
                <Tile icon="code" title="Move function" sub="builtin_authenticator_v1" />
                <Arrow />
                <div className="tile start">
                    <span className="verdict">
                        <Icon name="check" size={22} color="var(--lime)" />
                        returns · accepted
                    </span>
                    <span className="verdict">
                        <Icon name="cross" size={22} color="var(--orange)" />
                        aborts · refused
                    </span>
                </div>
            </div>

            <div className="actions">
                <ActionButton action={send} icon="plane" disabled={!ready}>
                    Send 0.1 IOTA
                </ActionButton>
                {account.kind === 'plain' && (
                    <span className="hint">Claim the address in stage 02 first.</span>
                )}
                {account.kind === 'smartAccount' && !account.builtin && (
                    <span className="hint">Switch back to a key in stage 06 first.</span>
                )}
            </div>

            <Points
                items={[
                    {
                        icon: 'envelope',
                        title: 'Two variants, one field',
                        text: 'Every transaction has a signature field. A plain address fills it with a SimpleSignature. An account fills it with a MoveAuthenticator, which names the account object and carries the signature as an argument.',
                    },
                    {
                        icon: 'code',
                        title: 'A Move function decides',
                        text: 'The node loads the account, reads which authenticator function it uses, and calls it. If the function returns, the transaction is accepted. If it aborts, it is refused.',
                    },
                    {
                        icon: 'key',
                        title: 'Nothing changes for the key',
                        text: 'A wallet that can sign for a plain address can sign for a SmartAccount. The bytes it signs are the same.',
                    },
                ]}
            />
            <OutcomeLine actions={[send]} />
        </>
    );
}
