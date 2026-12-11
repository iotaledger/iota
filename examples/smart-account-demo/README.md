# SmartAccount demo

A browser demo of `SmartAccount`, the built-in abstract account of IOTA, for developers who want to see what it does and how it works. It runs against devnet.

The page has three parts. A rail at the top lists eight stages, and any of them can be opened at any time. A panel on the left shows what the wallet's address is on chain right now: a plain address or a `SmartAccount`, its sign-in rule, the key attached to it, the keys the wallet holds, and what it has sent. The stage that is open fills the rest: a graphic, the actions, and a few short explanations.

1. **Plain address.** One Ed25519 key, the address it derives, and a transfer with a plain signature.
2. **Claim.** A `ClaimAccount` transaction turns the address into a `SmartAccount` object whose ID is the address. The key signs the claim, which proves ownership of the key. Afterwards the node refuses a second claim and a plain signature.
3. **Send.** The signature field of a transaction holds a `SimpleSignature` for a plain address and a `MoveAuthenticator` for an account. The stage shows both, with the same signature inside.
4. **Find by key.** A wallet that only holds a public key asks which accounts the key is attached to, over JSON-RPC, GraphQL and gRPC. The requests and the responses are shown below the graphic.
5. **Rotate key.** A new key takes over and the address stays the same. The stage shows what the key proof names, and who signs what.
6. **Custom auth.** The account switches to a password authenticator published from [`move/password_authenticator`](move/password_authenticator), sends with the password, and switches back to a key.
7. **Cost.** Gas for the same transfer signed the three ways, and for the one-time transactions.
8. **Summary.** What to remember, and how a new signature scheme reaches an account later.

## Run it

```sh
pnpm install
pnpm dev        # http://localhost:5199
```

The page opens on devnet. The devnet faucet is a website with a captcha, so stage 01 links to it with the wallet's address filled in.

To run against a local network instead, start one and open `http://localhost:5199/?network=localnet`:

```sh
iota-localnet start --force-regenesis --with-faucet
```

A local network started this way has no GraphQL service, so that one lookup in stage 04 shows as unreachable there. No block explorer shows a local network, so the page shows transaction digests and object IDs without links there.

The wallet's keys and its log are kept in the browser's `localStorage`. They are test keys: do not send anything of value to this wallet.

## How it is built

Everything that talks to the chain is in [`src/lib`](src/lib), without UI code. The React components in [`src/ui`](src/ui) render what it returns. Each stage is one file in [`src/ui/steps`](src/ui/steps).

| File                                         | What it does                                                                        |
| -------------------------------------------- | ----------------------------------------------------------------------------------- |
| [`claim.ts`](src/lib/claim.ts)               | Encodes a `ClaimAccount` transaction and computes its gas budget                    |
| [`encoding.ts`](src/lib/encoding.ts)         | The hash a key is indexed under, the transaction nonce, and the text of a key proof |
| [`authenticate.ts`](src/lib/authenticate.ts) | Signs with a plain signature, the built-in authenticator or the password            |
| [`transactions.ts`](src/lib/transactions.ts) | Transfer, key rotation, publish, and switching between authenticators               |
| [`account.ts`](src/lib/account.ts)           | Reads whether an address is a `SmartAccount`, and its authenticator and key         |
| [`discovery.ts`](src/lib/discovery.ts)       | The lookups by public key over JSON-RPC, GraphQL and gRPC                           |
| [`session.ts`](src/lib/session.ts)           | The wallet: its keys, its state, and one method per action of the demo              |

The demo uses `@iota/iota-sdk` 1.17 from npm. That version signs with a `MoveAuthenticator`, but it does not have the pieces below yet, so the demo has its own:

- the `ClaimAccount` transaction kind, as a BCS schema in `claim.ts`;
- the key proof text and the transaction nonce, in `encoding.ts`;
- the lookups by public key, as plain requests in `discovery.ts`.

Three details are easy to get wrong:

- **A key proof names the transaction's gas coin.** The nonce in the proof is a hash of the first gas coin's reference, so the wallet picks the gas coin before the key signs. The SDK sets a gas budget by simulating without gas coins, which gives another nonce and makes the proof fail, so `transactions.ts` simulates with the real coin instead.
- **A simulation runs no authenticator.** The SDK's gas budget for a transaction sent by the account leaves out the gas of authentication, so `transactions.ts` adds the protocol parameter `max_auth_gas`, the most that authentication may use, to every budget of the account.
- **gRPC needs a relay.** A node serves native gRPC, which a web page cannot call. [`server/grpc-relay.ts`](server/grpc-relay.ts) adds a route to the Vite dev server that makes the call. The page names a network of [`config.ts`](src/lib/config.ts), not an endpoint, so the relay calls only those nodes. The demo therefore needs `pnpm dev`; a static build has no gRPC lookup. The `.proto` files in [`proto`](proto) are copied from the `iota-sdk-grpc-types` crate, version 1.1.0.

## The password authenticator

[`password_authenticator.move`](move/password_authenticator/sources/password_authenticator.move) stores the hash of a password on the account and accepts a transaction that carries the password.

It is a hello-world example and does not protect an account: the password is an argument of the transaction, so everyone who sees one transaction can take over the account. The demo suggests a random password for each wallet, so that no two demo accounts share one. `remove_password_hash` refuses to remove the hash while the account still uses the authenticator, so the switch back to a key removes it after the switch.

The compiled package is checked in at `src/lib/generated/password_authenticator.json`, and the demo publishes it from the wallet in stage 06. To compile it again after a change, with an `iota` CLI of the network's version:

```sh
pnpm build:move                      # or: IOTA_BIN=/path/to/iota pnpm build:move
```

## Check it end to end

`scripts/e2e.ts` runs every action of the stages from Node and checks the outcome of each, including the transactions the node must refuse.

```sh
pnpm e2e                             # against a local network
NETWORK=devnet pnpm e2e              # prints an address to fund at the faucet, then waits
```
