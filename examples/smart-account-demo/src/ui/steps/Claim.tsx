// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { useAction, useDemo } from '../context.js';
import { DEMO_AMOUNT, DEMO_RECIPIENT } from '../demo.js';
import { iota, short } from '../format.js';
import { Icon } from '../icons.js';
import { ActionButton, Chiplet, OutcomeLine, Points, StageHead } from '../parts.js';

export function Claim() {
    const { session, snapshot } = useDemo();
    const claimed = snapshot.account.kind === 'smartAccount';
    const address = short(snapshot.address, 6, 4);

    const claim = useAction(
        () => session.claim(),
        (sent) =>
            `Claimed. Your address is a SmartAccount object now. Gas ${iota(sent.gas.net, 9)} IOTA.`,
    );
    const claimAgain = useAction(
        () => session.claim(),
        () => 'The node accepted a second claim.',
    );
    const plainSend = useAction(
        () =>
            session.send(DEMO_RECIPIENT, DEMO_AMOUNT, {
                authentication: { kind: 'plain', keypair: session.keypair(0) },
            }),
        () => 'The node accepted a plain signature.',
    );

    return (
        <>
            <StageHead number={2} title="Claim">
                One transaction turns your address into a SmartAccount object. The address and your
                coins stay where they are.
            </StageHead>

            <div className="group">
                <div className={claimed ? 'rail claimed' : 'rail'} aria-hidden="true">
                    <div className="track" />
                    <div className="fill" />
                    <div className="station first" />
                    <div className="station second" />
                    <div className="station third" />
                    <div className="token">{address}</div>
                </div>
                <div className="grid-3">
                    <div className={claimed ? 'tile' : 'tile lime'}>
                        <Icon name="hex" size={36} color="var(--text)" />
                        <span className="tile-title">Plain address</span>
                        <span className="tile-sub">no object yet</span>
                    </div>
                    <div className="tile">
                        <Icon name="plane" size={36} />
                        <span className="tile-title">ClaimAccount</span>
                        <span className="tag">transaction type</span>
                        <span className="chiplets">
                            <Chiplet icon="key">carries the key</Chiplet>
                            <Chiplet icon="pen">signed by Key 1</Chiplet>
                        </span>
                        <span className="lab">Additional rules</span>
                        <span className={claimed ? 'rules passed' : 'rules'}>
                            <span>
                                <i />
                                key matches address
                            </span>
                            <span>
                                <i />
                                valid signature
                            </span>
                            <span>
                                <i />
                                first claim
                            </span>
                        </span>
                    </div>
                    <div className={claimed ? 'tile lime' : 'tile dashed'}>
                        <Icon name="object" size={36} />
                        <span className="tile-title">SmartAccount</span>
                        <span className="tag">
                            <Icon name="db" size={14} />
                            object in the ledger
                        </span>
                        <span className="tile-sub">ID {address}</span>
                        <span className="chiplets">
                            <Chiplet icon="pin">same address</Chiplet>
                            <Chiplet icon="shield">built-in</Chiplet>
                            <Chiplet icon="key">Key 1</Chiplet>
                            <Chiplet icon="coins">coins stay</Chiplet>
                        </span>
                    </div>
                </div>
            </div>

            <div className="actions">
                {!claimed && (
                    <ActionButton action={claim} icon="plane" disabled={snapshot.balance === 0n}>
                        Claim this address
                    </ActionButton>
                )}
                {!claimed && snapshot.balance === 0n && (
                    <span className="hint">Get test funds in stage 01 first.</span>
                )}
                {claimed && (
                    <>
                        <ActionButton action={claimAgain} icon="cross" kind="probe">
                            Try: claim again
                        </ActionButton>
                        <ActionButton action={plainSend} icon="cross" kind="probe">
                            Try: plain signature
                        </ActionButton>
                    </>
                )}
            </div>

            <Points
                items={[
                    {
                        icon: 'pen',
                        title: 'The signature is the proof',
                        text: 'ClaimAccount is a transaction type of its own, not a Move call. It holds only your public key, and that key signs it. The node also checks that the key derives the address, so nobody can claim an address that is not theirs.',
                    },
                    {
                        icon: 'object',
                        title: 'The address becomes an object ID',
                        text: 'A SmartAccount is an object stored in the ledger, like a coin or an NFT. The sign-in rule and the key are fields of that object. That is why both can be replaced later without touching the address.',
                    },
                    {
                        icon: 'once',
                        title: 'It happens once',
                        text: 'A second claim is refused. So is a plain signature: from now on the account speaks through its authenticator.',
                    },
                ]}
            />
            <OutcomeLine actions={[claim, claimAgain, plainSend]} />
        </>
    );
}
