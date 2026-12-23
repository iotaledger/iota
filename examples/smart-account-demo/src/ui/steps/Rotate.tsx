// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import { useAction, useDemo } from '../context.js';
import { DEMO_AMOUNT, DEMO_RECIPIENT } from '../demo.js';
import { short } from '../format.js';
import { Arrow, Icon } from '../icons.js';
import { ActionButton, OutcomeLine, Points, StageHead } from '../parts.js';

/** Reads one line of a key proof, such as `nonce`. */
function proofLine(proof: string | undefined, name: string): string | undefined {
    return proof
        ?.split('\n')
        .find((line) => line.startsWith(`${name}: `))
        ?.slice(name.length + 2);
}

export function Rotate() {
    const { session, snapshot } = useDemo();
    const { account, activeKey, keys } = snapshot;
    const ready = account.kind === 'smartAccount' && account.builtin && activeKey !== null;
    const rotation = snapshot.log.find((entry) => entry.action === 'rotateKey');
    const rotated = rotation !== undefined;

    // After a rotation the two tiles show it: the key that left and the key that took over.
    // Before one, they show the attached key and the key a rotation would create.
    const to = rotated && activeKey !== null ? activeKey : keys.length;
    const from = rotated ? Math.max(0, to - 1) : (activeKey ?? 0);
    const fromAttached = ready && activeKey === from;
    const toAttached = ready && activeKey === to;

    const rotate = useAction(
        () => session.rotateKey(),
        () => 'Rotated. The new key unlocks the account, at the same address.',
    );
    const sendWithOld = useAction(
        () =>
            session.send(DEMO_RECIPIENT, DEMO_AMOUNT, {
                authentication: {
                    kind: 'builtin',
                    keypair: session.keypair(from),
                    account: snapshot.address,
                },
            }),
        () => 'The node accepted a key that was rotated out.',
    );

    const nonce = proofLine(rotation?.keyProof, 'nonce');
    const epoch = proofLine(rotation?.keyProof, 'valid until epoch');

    return (
        <>
            <StageHead number={5} title="Rotate the key">
                The account replaces its key in a transaction it sends itself. The address stays,
                because it is the ID of the object and not a hash of the key.
            </StageHead>

            <div className="group">
                <div className="address-bar">
                    <span>
                        <Icon name="pin" size={20} color="var(--lime)" />
                        {short(snapshot.address, 6, 4)}
                    </span>
                    <span className="lab lime">unchanged</span>
                </div>
                <div className="flow">
                    <div className={`tile low ${fromAttached ? 'lime' : 'off'}`}>
                        <Icon name="key" size={32} />
                        <span className="tile-title">Key {from + 1}</span>
                        <span className="lab" style={{ color: 'inherit' }}>
                            {fromAttached ? 'attached' : rotated ? 'rotated out' : 'detached'}
                        </span>
                    </div>
                    <Arrow />
                    <div className={`tile low ${toAttached ? 'lime' : rotated ? 'off' : 'dashed'}`}>
                        <Icon name="key" size={32} />
                        <span className="tile-title">Key {to + 1}</span>
                        <span className="lab" style={{ color: 'inherit' }}>
                            {toAttached ? 'attached' : rotated ? 'detached' : 'not created yet'}
                        </span>
                    </div>
                </div>
            </div>

            <div className="split">
                <div className="jobs">
                    <span className="lab">Two keys, two jobs</span>
                    <div className="job">
                        <span className="pill">
                            <Icon name="key" size={18} />
                            Key {from + 1}
                        </span>
                        <Arrow />
                        <span className="pill">
                            <Icon name="plane" size={18} />
                            signs the transaction
                        </span>
                    </div>
                    <span className="quote">“The account replaces its key.”</span>
                    <div className="job">
                        <span className="pill lime">
                            <Icon name="key" size={18} />
                            Key {to + 1}
                        </span>
                        <Arrow />
                        <span className="pill lime">
                            <Icon name="doc" size={18} />
                            signs the key proof
                        </span>
                    </div>
                    <span className="quote">“I agree to be this account’s key.”</span>
                    <span className="note-text">
                        The proof travels inside the transaction. The node checks both signatures,
                        then attaches Key {to + 1}.
                    </span>
                </div>

                <div className="proof">
                    <div className="proof-head">
                        <strong>
                            <Icon name="doc" size={22} />
                            Key proof
                        </strong>
                        <span className="lab">one use</span>
                    </div>
                    <div className="proof-row">
                        <Icon name="globe" size={22} color="var(--lime)" />
                        <strong>Only on this network</strong>
                        <span>
                            <span className="tag">chain ID</span>
                            <span style={{ color: 'var(--text)' }}>{snapshot.chainId}…</span>
                        </span>
                    </div>
                    <div className="proof-row">
                        <Icon name="object" size={22} color="var(--lime)" />
                        <strong>Only for this account</strong>
                        <span>{short(snapshot.address, 6, 4)}</span>
                    </div>
                    <div className="proof-row">
                        <Icon name="once" size={22} color="var(--lime)" />
                        <strong>Only in this transaction</strong>
                        <span title={nonce}>
                            {nonce ? `nonce ${short(nonce, 4, 4)}` : 'nonce of its gas coin'}
                        </span>
                    </div>
                    <div className="proof-row">
                        <Icon name="clock" size={22} color="var(--lime)" />
                        <strong>
                            {epoch ? `Only until epoch ${epoch}` : 'Only until the next epoch'}
                        </strong>
                    </div>
                    <div className="proof-foot">
                        <Icon name="pen" size={22} />
                        Signed by Key {to + 1} · personal message
                    </div>
                </div>
            </div>

            <div className="actions">
                <ActionButton
                    action={rotate}
                    icon="key"
                    kind={rotated ? 'outline' : 'primary'}
                    disabled={!ready}
                >
                    {rotated ? 'Rotate again' : `Rotate to Key ${to + 1}`}
                </ActionButton>
                {rotated && (
                    <ActionButton action={sendWithOld} icon="cross" kind="probe" disabled={!ready}>
                        Try: send with Key {from + 1}
                    </ActionButton>
                )}
                {sendWithOld.pending && (
                    <span className="hint">
                        The node retries for about 30 seconds before it refuses.
                    </span>
                )}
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
                        icon: 'once',
                        title: 'Single use',
                        text: 'The nonce is a hash of the gas coin the transaction pays with, and a coin version is spent once. So the proof fits exactly one transaction, and the wallet picks the gas coin before the new key signs.',
                    },
                    {
                        icon: 'key',
                        title: 'The new key must agree',
                        text: 'The new key is not the account’s key yet, so it cannot sign the transaction. It signs its agreement separately. Without that, anyone could attach a key they do not hold.',
                    },
                    {
                        icon: 'wallet',
                        title: 'Nothing new for wallets',
                        text: 'The proof is readable text, signed as a personal message. Browser wallets already sign personal messages and show the user the text.',
                    },
                ]}
            />
            <OutcomeLine actions={[rotate, sendWithOld]} />
        </>
    );
}
