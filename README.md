# Turbin3 Q4 2026: Week 5 (Metaplex Core NFT Staking)

An NFT staking program built on Metaplex Core plugins, written from scratch in Anchor and tested in LiteSVM against the real Core program. Staked NFTs never leave the owner's wallet: they are frozen in place, and the staking data lives on the NFT itself.

| Part | File |
|------|------|
| Program (8 instructions) | [`programs/staking/src/lib.rs`](programs/staking/src/lib.rs) |
| 9 LiteSVM tests | [`programs/staking/tests/staking.rs`](programs/staking/tests/staking.rs) |
| Metaplex Core program, dumped from mainnet | `tests/fixtures/mpl_core.so` |

Assignment checklist:

1. **`claim_rewards`**: mints the rewards earned so far to the owner's ATA. The NFT stays staked and frozen.
2. **`burn_staked_nft`**: pays the pending rewards plus a one-time bonus, then the program burns the NFT through its BurnDelegate.
3. **Collection stats**: a `total_staked` Attribute on the collection, +1 on stake and -1 on unstake and burn.
4. **Extension, Oracle plugin**: transfers are allowed only from 9:00 to 17:00 UTC, enforced by Core through an Oracle plugin adapter on the collection. A permissionless crank keeps the oracle current and is paid for flipping it on time.

## Run it

You need Rust and the Solana platform tools (`cargo-build-sbf`). The tests load the compiled program and the Core program from `tests/fixtures`:

```bash
(cd programs/staking && cargo-build-sbf)
cargo test --test staking
```

`tests/fixtures/mpl_core.so` is the Core program (`CoREENxT6tW1HoK8ypY1SxRMZTcVPm7R94rH4PZNhX7d`) dumped from mainnet, the same as `solana program dump`. SHA-256 `51d41542…3dc209`.

![All tests passing](tests-passing.png)

## Accounts

```
config       PDA ["config", collection]  admin, collection, rewards_per_day, burn_bonus, bumps
                                         update authority of the collection; signs every Core CPI
reward_mint  PDA ["rewards", config]     SPL mint, 6 decimals, mint authority = config
oracle       PDA ["oracle"]              the Oracle plugin's base account (static address)
crank_vault  PDA ["crank_vault"]         SOL that pays the crank
```

Core puts the rest on the NFT and the collection:

| Where | Plugin | Authority | Holds |
|-------|--------|-----------|-------|
| NFT (while staked) | FreezeDelegate `{ frozen: true }` | config PDA | the lock |
| NFT (while staked) | BurnDelegate | config PDA | permission to burn for the bonus |
| NFT | Attributes | update authority (config) | `staked_at`, `last_claim` |
| Collection | Attributes | update authority (config) | `total_staked` |
| Collection | Oracle adapter | — | `Transfer` check with REJECT capability, reads `oracle` |

There is no separate stake account per NFT. Everything the program needs to know about a stake is read from the NFT's plugins with `fetch_asset_plugin`.

## Instructions

| Instruction | Who | What it does |
|-------------|-----|--------------|
| `initialize(name, uri, rewards_per_day, burn_bonus)` | admin | Creates the config, the reward mint and the oracle, then the collection with `total_staked = 0` and the Oracle adapter. |
| `mint_nft(name, uri)` | anyone | Mints an NFT into the collection. The config PDA signs as collection authority. |
| `stake` | owner | Adds FreezeDelegate (frozen) and BurnDelegate, both with the config PDA as authority. Writes `staked_at` and `last_claim` on the NFT. `total_staked += 1`. |
| `claim_rewards` | owner | Mints `(now - last_claim) * rewards_per_day / 86400` and moves `last_claim` to now. The NFT stays frozen. |
| `unstake` | owner | Pays pending rewards, thaws, removes both delegates, clears the attributes. `total_staked -= 1`. |
| `burn_staked_nft` | owner | Pays pending rewards + `burn_bonus`, thaws, and burns through the BurnDelegate. `total_staked -= 1`. |
| `update_oracle` | anyone | Sets the oracle's Transfer result from the clock, and pays the caller if they were on time. |
| `transfer_nft` | owner | Core `TransferV1`, with the oracle passed as a remaining account. |

`stake`, `claim_rewards`, `unstake` and `burn_staked_nft` use the same accounts, so they share one `StakeAction` struct. Each one first checks that the signer owns the NFT and that the NFT is in this collection.

### Who signs what

Core splits plugins into **owner-managed** (FreezeDelegate, BurnDelegate, TransferDelegate) and **authority-managed** (Attributes). That decides who must sign:

- **Adding** the freeze and burn delegates needs the owner's signature. The owner passes it through to the CPI, and sets the config PDA as the plugin's authority.
- **Thawing** needs the FreezeDelegate's authority, so only the program can unfreeze. The owner can't unfreeze without going through `unstake` or `burn_staked_nft`.
- **Removing** the delegates on unstake needs the owner again, after the program has thawed.
- **Attributes** on the NFT and on the collection belong to the update authority. The NFT's update authority is the collection, and the collection's is the config PDA, so the program signs with the config seeds.

**Burning needs a thaw first.** A frozen FreezeDelegate rejects every transfer and burn, including one by the BurnDelegate. So `burn_staked_nft` sets `frozen = false` and then burns in the same instruction. If the burn failed, the thaw would roll back too.

## Oracle plugin (extension)

Core supports **external plugin adapters**: plugins whose logic lives in another account. An Oracle adapter tells Core which account to read before a lifecycle event. My collection's adapter checks `Transfer` only, with the REJECT capability:

```rust
OracleInitInfo {
    base_address: oracle,                                     // PDA ["oracle"]
    lifecycle_checks: vec![(Transfer, ExternalCheckResult { flags: CAN_REJECT })],
    results_offset: Some(ValidationResultsOffset::Anchor),    // skip the 8-byte discriminator
    ..
}
```

The oracle account is an Anchor account whose data after the discriminator is exactly Core's `OracleValidation` layout: `V1 { create, transfer, burn, update }`, each `Approved | Rejected | Pass`. I wrote my own Borsh enums with the same layout, so the program doesn't depend on mpl-core's Borsh version. With only REJECT capability, `Pass` means "no objection" and `Rejected` blocks the transfer.

`update_oracle` sets `transfer` to `Pass` from 9:00 to 17:00 UTC and `Rejected` otherwise. Anyone can call it. To pay the cranker without letting people farm the vault, it pays `CRANK_REWARD` (0.001 SOL) only when the call:
1. actually changes the state, and
2. comes within 15 minutes after the open or close.

So the first person to crank after 17:00 gets paid, and repeated or late calls get nothing.

**Tests:** a transfer at 10:00 works. At 20:00 after a crank, Core rejects it in its external-plugin check, not in the freeze check. At 9:05 the next day it works again. The crank is paid at 17:05, not paid for a repeat call, and not paid for a correct but late flip at 9:40.

To check these tests really test the oracle, I changed `transfer_result` to always return `Pass` and rebuilt. Exactly the two oracle tests failed. Then I restored it.

### The gap: the oracle is only as fresh as its last crank

`the_oracle_is_only_as_fresh_as_its_last_crank`: at 20:00, if nobody has cranked since the afternoon, the oracle still says `Pass` and the transfer goes through. Core reads the account; it doesn't run my program. So the rule is enforced by whoever cranks it, and the crank reward is what makes the rule hold in practice. Ways to tighten it:
- Make the window reward larger than the transaction fee, so bots compete to be first.
- Have `transfer_nft` crank the oracle in the same transaction before transferring. Transfers through my program would then always be correct, but transfers sent straight to Core would still read the stale state.

## Tests

| Test | Checks |
|------|--------|
| `initialize_creates_the_collection_with_stats_and_oracle` | update authority = config, `total_staked = 0`, one oracle adapter pointing at the oracle PDA |
| `stake_freezes_the_nft_and_counts_it_on_the_collection` | NFT stays in the wallet, frozen with config authority; counter goes 1, 2; a frozen NFT can't be transferred; staking twice fails |
| `claim_rewards_keeps_the_nft_staked` | 1 day = 100 tokens, still frozen; the next claim counts from the last claim |
| `unstake_pays_unfreezes_and_decrements` | 2 days of rewards, both delegates gone, counter back to 0, then transfer and restake by the new owner |
| `burn_staked_nft_pays_the_bonus_and_burns` | rewards + 1,000 bonus, a 1-byte tombstone left, counter decremented; an unstaked NFT can't be burned for the bonus |
| `only_the_owner_can_claim_unstake_or_burn` | `NotOwner` for all three |
| `oracle_blocks_transfers_outside_trading_hours` | see above |
| `the_oracle_is_only_as_fresh_as_its_last_crank` | see above |
| `crank_is_paid_only_for_flipping_near_the_boundary` | see above |

## What I learned

**The NFT can be its own database.** A common staking design keeps a separate stake account per NFT. With Core, Attributes on the asset hold `staked_at` and `last_claim`, and Attributes on the collection hold the global count. Anyone can read them from the asset, with no extra accounts or indexer.

**Freezing in place is better than escrow.** The NFT stays in the owner's wallet the whole time, so wallets and marketplaces still show who owns it. The FreezeDelegate's authority (my PDA) is what makes the lock trustworthy: the owner can't unfreeze it by themselves.

**Burn is blocked by freeze, even for the BurnDelegate.** Core checks every plugin on every lifecycle event, and a frozen FreezeDelegate rejects burns no matter who sends them.

**Core still leaves a 1-byte tombstone after a burn**, the same thing I found in week 1 with the JS SDK.

**The mpl-core crate works with Anchor 1.x without its `anchor` feature.** That feature pulls in Anchor 0.31/0.32. The default build uses `solana-program` 3, which matches Anchor 1.x, so the CPI builders take Anchor's `AccountInfo`s directly.

## Where this applies

- **Loyalty and gaming**: staking for points without escrow, so the NFT still shows in the wallet and can keep being used in-game while staked.
- **Burn-to-redeem**: a large one-time payout for permanently retiring an NFT, which reduces supply. The bonus is a design lever for collection economics.
- **Rule-bound assets**: the oracle pattern can enforce any rule computed off-chain or by a crank, such as trading hours, KYC status or sale windows. Core applies it to every transfer, even ones that don't go through your program.
