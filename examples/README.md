## Examples

These examples demonstrate how to work with kona crates.
Some examples are isolated services broken out from OP Stack components.

To run an example, use the command `cargo run -p <example>`.

If you have an idea for a new example, [open an issue][issue].
Otherwise if you already have an example you'd like to add, open a PR!

#### Ethscriptions Derivation Compare

Compares Ethscriptions L1→L2 derivation (derived payload transactions) against a live L2 RPC.

```sh
L1_RPC=<L1_RPC> \
L2_RPC=https://mainnet.ethscriptions.com/ \
cargo run -p ethscriptions-derivation-compare -- 1999990 2000010
```

Note: the Ethscriptions derivation implementation in this fork targets post-import, post-fork behavior
and may not match very early chain history.

#### Discovery



<!-- Links -->

[issue]: https://github.com/op-rs/kona/issues/new
