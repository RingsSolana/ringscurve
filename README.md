# rings_curve

Solana program for Rings Curve. Every coin gets its own constant product bonding curve, from a 30 SOL to a 420 SOL
market cap, and once the curve sells out the coin keeps trading as a pool on the same reserves. A coin can also run
its curve in USDC. People still pay and get SOL, the program swaps for them in the same instruction.

A loans coin keeps its 0.7% as a pot its holders borrow from. `borrow` lends 98% of a share of it against tokens
locked in the curve, with no deadline and no interest, and `repay` brings the same back and unlocks them.

Trades only happen inside the program's ring in Helius's shielded pool. A relayer sends them for the trader (ours, or
one the upgrade authority adds to the list), so the trader's wallet never shows up in a trade.

The app that runs terminal.rings.run and curve.rings.run is in
[ringsterminal](https://github.com/RingsSolana/ringsterminal).

Live on devnet as `BGKujTTHo42nrHgaU6hJ9X8Wuzy2rMNwaiQssfvqring`, built with the `devnet` feature (a hundredth of the
SOL, so 0.3 to 4.2).

- `programs/rings_curve/src/lib.rs` - accounts, instructions, events, errors
- `programs/rings_curve/src/math.rs` - curve, pool and fee math
- `programs/rings_curve/tests` - LiteSVM tests
- `tests/` - stand-ins the tests load (the pool, a swap and a cpi caller), never deployed

There's no IDL, `idl-build` doesn't compile. The launch args, the curve's tail and the relayer list are encoded by
hand, see the codecs in lib.rs.

## Build and test

You need cargo-build-sbf from Solana 4.3.2, older ones dont have `--arch v3`.

```sh
cd programs/rings_curve
cargo build-sbf --tools-version v1.54 --arch v3
cargo build-sbf --tools-version v1.54 --arch v3 --features devnet --sbf-out-dir ../../target/deploy-devnet
cd ../..
for p in tests/*/; do (cd $p && cargo build-sbf --tools-version v1.54 --arch v3); done
cargo test -p rings_curve
cargo test -p rings_curve --features devnet
```

The tests won't load a .so that's older than its sources, so build again after changing anything.

## License

MIT
