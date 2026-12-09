# SmartAccount examples

Rust programs for the SmartAccount pages of the developer documentation, built on the crates.io IOTA Rust SDK over gRPC. Each runs against a local network started with:

```bash
iota-localnet start --force-regenesis --with-faucet
```

Run one from the repository root with:

```bash
cargo run --manifest-path docs/examples/rust/Cargo.toml --example smart-account-<name>
```

| Example                              | Page                                                                            |
| ------------------------------------ | ------------------------------------------------------------------------------- |
| `smart-account-create`               | Create a SmartAccount with a Public Key                                         |
| `smart-account-send`                 | Send a Transaction from a SmartAccount                                          |
| `smart-account-rotate-public-key`    | Rotate the Public Key of a SmartAccount                                         |
| `smart-account-switch-authenticator` | Switch a SmartAccount Between the Built-in and a Custom Authenticator           |
| `smart-account-claim`                | Claim an Address with ClaimAccount                                              |
| `smart-account-find-by-key`          | Find the SmartAccounts of a Public Key (set `GRAPHQL_URL` for the GraphQL step) |
| `smart-account-read`                 | Read a SmartAccount                                                             |
| `smart-account-gas-budget`           | Set the Gas Budget of a SmartAccount Transaction                                |
| `smart-account-tutorial`             | Tutorial: Create and Use a SmartAccount                                         |

The pages embed parts of these files and of `../src/smart_account.rs` by line number. When you change a file, check the `#L` ranges of the pages that embed it, under `docs/content/developer/account-abstraction/how-tos/smart-account/` and `docs/content/developer/tutorials/account-abstraction/`.
