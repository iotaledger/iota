# SmartAccount custom authenticator Move Example

This example is a custom authenticator for `iota::smart_account::SmartAccount`. `ed25519_authenticator::authenticate` checks an Ed25519 signature over the transaction digest against a public key kept in a field of the account, added with `add_public_key`.

A `SmartAccount` switches to it from the built-in authenticator with `smart_account_builtin_authenticator::rotate_to_custom_authenticator_v1`, and back with `rotate_to_builtin_authenticator_v1`. The Rust program `docs/examples/rust/smart_account/switch_authenticator.rs` publishes the package and does both on a local network:

```bash
iota-localnet start --force-regenesis --with-faucet
cargo run --manifest-path docs/examples/rust/Cargo.toml --example smart-account-switch-authenticator
```

`remove_public_key` refuses to remove the key while the account still uses this authenticator, which could then authenticate nothing, not even the switch back. Switch first, then remove the key: the Rust program does both in one transaction.

The signature covers the transaction digest, so it binds the whole transaction, sender, inputs and gas included. That is enough for an account that sends its own transactions. It is not a sponsor policy: an account that pays for other senders' transactions needs an authenticator that checks who it sponsors, as the guide "Binding Sponsor Approval to Sender Identity" in the developer documentation explains.

See the how-to "Switch a SmartAccount Between the Built-in and a Custom Authenticator" in the developer documentation.
