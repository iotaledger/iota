# SmartAccount Allowed Authenticators Move Example

An extension for `0x2::smart_account::SmartAccount` that limits the authenticators an account can rotate to. It uses the framework's rotation rules (`0x2::smart_account_rotation_rules`): the `allowed_authenticators` module attaches the rule `AllowedAuthenticatorsRule`, whose config is the list of allowed authenticators, and approves a rotation only to an authenticator in that list.

The list can be attached:

- while building an account, with `allowed_authenticators::with_allowed_authenticators`, e.g. on top of `0x2::smart_account_builtin_authenticator::builder_v1`;
- to an account that already exists, with `allowed_authenticators::attach_allowed_authenticators`, in a transaction sent by the account.

The list can only shrink (`disallow_authenticator`) and the rule can't be removed, so whoever controls the account's current authenticator can't widen it. Include the built-in authenticator in the list for the account to be able to rotate back to it.

The package also holds two authenticators for `SmartAccount` to fill the list, adapted from the other examples in this directory:

- `ed25519_authenticator`, from `public_key_authentication`: checks an Ed25519 signature of the transaction digest against an Ed25519 public key the account keeps in its own field (`set_public_key`);
- `time_locked_authenticator`, from `time_locked`: the same check, once the epoch timestamp reaches an unlock time stored on the account.

Those examples' helpers take the account's `UID`, which only the framework can reach for a `SmartAccount`, so these two read the account through the `SmartAccount` field functions instead. They can't use the built-in authenticator's key: `0x2::smart_account_builtin_authenticator` detaches it whenever the account rotates to a custom authenticator.

## Rotating the authenticator

With the list attached, `0x2::smart_account::rotate_auth_function_ref_v1` aborts and a rotation needs a receipt from every rule attached to the account. A rotation between custom authenticators is confirmed with `0x2::smart_account_rotation_rules::confirm_auth_function_ref_rotation_v1`. A rotation to or from the built-in authenticator goes through `0x2::smart_account_builtin_authenticator`, which attaches or detaches the public key together with the rotation, since an account has the built-in authenticator and its key together or neither:

```move
let mut request = smart_account_rotation_rules::request_auth_function_ref_rotation_v1(
    &account,
    new_custom_authenticator,
    ctx,
);
allowed_authenticators::approve_auth_rotation(&account, &mut request);
smart_account_builtin_authenticator::rotate_to_custom_authenticator_with_request_v1(
    &mut account,
    request,
    ctx,
);
```

`allowed_authenticators::rotate_to_custom_authenticator_v1` and `allowed_authenticators::rotate_to_builtin_authenticator_v1` do this in one call when `AllowedAuthenticatorsRule` is the only rule attached to the account.

## How to run the tests

```bash
iota move test --path examples/move/abstract_iota_accounts/smart_account_allowed_authenticators
```
