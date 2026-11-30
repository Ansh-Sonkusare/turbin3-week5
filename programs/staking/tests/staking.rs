use anchor_lang::{
    prelude::{Clock, Pubkey},
    solana_program::instruction::Instruction,
    system_program, AccountDeserialize, InstructionData, ToAccountMetas,
};
use anchor_spl::{associated_token, token};
use litesvm::{types::TransactionResult, LiteSVM};
use litesvm_token::{get_spl_account, spl_token::state::Account as TokenAccount};
use mpl_core::{
    types::{PluginAuthority, UpdateAuthority},
    Asset, Collection,
};
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::Transaction;
use staking::{accounts, instruction, Oracle, OracleValidation, ValidationResult, CRANK_REWARD};

const DAY: i64 = 86_400;
const HOUR: i64 = 3_600;
/// Some day, at 00:00 UTC.
const MIDNIGHT: i64 = 20_000 * DAY;
const REWARDS_PER_DAY: u64 = 100_000_000; // 100 tokens
const BURN_BONUS: u64 = 1_000_000_000; // 1,000 tokens

struct World {
    svm: LiteSVM,
    admin: Keypair,
    collection: Pubkey,
}

impl World {
    /// Starts at 10:00 UTC, inside trading hours.
    fn new() -> Self {
        let mut svm = LiteSVM::new();
        svm.add_program(
            mpl_core::ID,
            include_bytes!("../../../tests/fixtures/mpl_core.so"),
        )
        .unwrap();
        svm.add_program(
            staking::ID,
            include_bytes!("../../../target/deploy/staking.so"),
        )
        .unwrap();
        let admin = Keypair::new();
        svm.airdrop(&admin.pubkey(), 100_000_000_000).unwrap();
        let mut w = World {
            svm,
            admin,
            collection: Pubkey::default(),
        };
        w.set_time(MIDNIGHT + 10 * HOUR);

        let collection = Keypair::new();
        w.collection = collection.pubkey();
        let ix = w.ix(
            accounts::Initialize {
                admin: w.admin.pubkey(),
                collection: collection.pubkey(),
                config: w.config(),
                reward_mint: w.reward_mint(),
                oracle: oracle(),
                mpl_core_program: mpl_core::ID,
                token_program: token::ID,
                system_program: system_program::ID,
            },
            instruction::Initialize {
                name: "Turbin3 Stakers".into(),
                uri: "https://example.com/collection.json".into(),
                rewards_per_day: REWARDS_PER_DAY,
                burn_bonus: BURN_BONUS,
            },
        );
        let admin = w.admin.insecure_clone();
        w.send(&admin, ix, &[&collection]).unwrap();
        w
    }

    fn set_time(&mut self, unix_timestamp: i64) {
        let mut clock = self.svm.get_sysvar::<Clock>();
        clock.unix_timestamp = unix_timestamp;
        self.svm.set_sysvar(&clock);
    }

    fn warp(&mut self, seconds: i64) {
        let now = self.now();
        self.set_time(now + seconds);
    }

    fn now(&self) -> i64 {
        self.svm.get_sysvar::<Clock>().unix_timestamp
    }

    fn config(&self) -> Pubkey {
        Pubkey::find_program_address(&[b"config", self.collection.as_ref()], &staking::ID).0
    }

    fn reward_mint(&self) -> Pubkey {
        Pubkey::find_program_address(&[b"rewards", self.config().as_ref()], &staking::ID).0
    }

    fn ix(&self, accounts: impl ToAccountMetas, data: impl InstructionData) -> Instruction {
        Instruction {
            program_id: staking::ID,
            accounts: accounts.to_account_metas(None),
            data: data.data(),
        }
    }

    fn send(&mut self, payer: &Keypair, ix: Instruction, extra: &[&Keypair]) -> TransactionResult {
        self.svm.expire_blockhash();
        let mut signers = vec![payer];
        signers.extend_from_slice(extra);
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer.pubkey()),
            &signers,
            self.svm.latest_blockhash(),
        );
        self.svm.send_transaction(tx)
    }

    fn user(&mut self) -> Keypair {
        let user = Keypair::new();
        self.svm.airdrop(&user.pubkey(), 10_000_000_000).unwrap();
        user
    }

    fn mint_nft(&mut self, owner: &Keypair) -> Pubkey {
        let asset = Keypair::new();
        let ix = self.ix(
            accounts::MintNft {
                owner: owner.pubkey(),
                asset: asset.pubkey(),
                collection: self.collection,
                config: self.config(),
                mpl_core_program: mpl_core::ID,
                system_program: system_program::ID,
            },
            instruction::MintNft {
                name: "Staker #1".into(),
                uri: "https://example.com/1.json".into(),
            },
        );
        self.send(owner, ix, &[&asset]).unwrap();
        asset.pubkey()
    }

    fn stake_action(
        &mut self,
        signer: &Keypair,
        asset: Pubkey,
        data: impl InstructionData,
    ) -> TransactionResult {
        let accounts = accounts::StakeAction {
            owner: signer.pubkey(),
            asset,
            collection: self.collection,
            config: self.config(),
            reward_mint: self.reward_mint(),
            owner_rewards: self.rewards_ata(&signer.pubkey()),
            mpl_core_program: mpl_core::ID,
            token_program: token::ID,
            associated_token_program: associated_token::ID,
            system_program: system_program::ID,
        };
        let ix = self.ix(accounts, data);
        self.send(signer, ix, &[])
    }

    fn stake(&mut self, owner: &Keypair, asset: Pubkey) -> TransactionResult {
        self.stake_action(owner, asset, instruction::Stake {})
    }
    fn claim(&mut self, owner: &Keypair, asset: Pubkey) -> TransactionResult {
        self.stake_action(owner, asset, instruction::ClaimRewards {})
    }
    fn unstake(&mut self, owner: &Keypair, asset: Pubkey) -> TransactionResult {
        self.stake_action(owner, asset, instruction::Unstake {})
    }
    fn burn(&mut self, owner: &Keypair, asset: Pubkey) -> TransactionResult {
        self.stake_action(owner, asset, instruction::BurnStakedNft {})
    }

    fn transfer(&mut self, owner: &Keypair, asset: Pubkey, to: Pubkey) -> TransactionResult {
        let ix = self.ix(
            accounts::TransferNft {
                owner: owner.pubkey(),
                asset,
                collection: self.collection,
                new_owner: to,
                oracle: oracle(),
                mpl_core_program: mpl_core::ID,
                system_program: system_program::ID,
            },
            instruction::TransferNft {},
        );
        self.send(owner, ix, &[])
    }

    fn crank(&mut self, cranker: &Keypair) -> TransactionResult {
        let ix = self.ix(
            accounts::UpdateOracle {
                cranker: cranker.pubkey(),
                oracle: oracle(),
                crank_vault: crank_vault(),
                system_program: system_program::ID,
            },
            instruction::UpdateOracle {},
        );
        self.send(cranker, ix, &[])
    }

    fn rewards_ata(&self, owner: &Pubkey) -> Pubkey {
        associated_token::get_associated_token_address(owner, &self.reward_mint())
    }

    fn rewards(&self, owner: &Keypair) -> u64 {
        get_spl_account::<TokenAccount>(&self.svm, &self.rewards_ata(&owner.pubkey()))
            .map_or(0, |a| a.amount)
    }

    fn asset(&self, asset: Pubkey) -> Box<Asset> {
        Asset::deserialize(&self.svm.get_account(&asset).unwrap().data).unwrap()
    }

    fn collection(&self) -> Box<Collection> {
        Collection::deserialize(&self.svm.get_account(&self.collection).unwrap().data).unwrap()
    }

    fn total_staked(&self) -> String {
        let attributes = self.collection().plugin_list.attributes.unwrap().attributes;
        let total = attributes
            .attribute_list
            .iter()
            .find(|a| a.key == "total_staked")
            .unwrap();
        total.value.clone()
    }

    fn is_frozen(&self, asset: Pubkey) -> bool {
        self.asset(asset)
            .plugin_list
            .freeze_delegate
            .is_some_and(|p| p.freeze_delegate.frozen)
    }

    fn transfer_rule(&self) -> ValidationResult {
        let account = self.svm.get_account(&oracle()).unwrap();
        let oracle = Oracle::try_deserialize(&mut account.data.as_ref()).unwrap();
        let OracleValidation::V1 { transfer, .. } = oracle.validation else {
            panic!()
        };
        transfer
    }
}

fn oracle() -> Pubkey {
    Pubkey::find_program_address(&[b"oracle"], &staking::ID).0
}

fn crank_vault() -> Pubkey {
    Pubkey::find_program_address(&[b"crank_vault"], &staking::ID).0
}

fn failed_with(result: TransactionResult, text: &str) -> bool {
    result.is_err_and(|e| e.meta.logs.iter().any(|l| l.contains(text)))
}

#[test]
fn initialize_creates_the_collection_with_stats_and_oracle() {
    let w = World::new();
    let collection = w.collection();
    assert_eq!(collection.base.update_authority, w.config());
    assert_eq!(w.total_staked(), "0");
    let oracles = collection.external_plugin_adapter_list.oracles;
    assert_eq!(oracles.len(), 1);
    assert_eq!(oracles[0].base_address, oracle());
    // 10:00 UTC: transfers allowed.
    assert_eq!(w.transfer_rule(), ValidationResult::Pass);
}

#[test]
fn stake_freezes_the_nft_and_counts_it_on_the_collection() {
    let mut w = World::new();
    let (alice, bob) = (w.user(), w.user());
    let a = w.mint_nft(&alice);
    let b = w.mint_nft(&bob);
    assert_eq!(
        w.asset(a).base.update_authority,
        UpdateAuthority::Collection(w.collection)
    );

    w.stake(&alice, a).unwrap();
    assert_eq!(w.total_staked(), "1");
    w.stake(&bob, b).unwrap();
    assert_eq!(w.total_staked(), "2");

    let asset = w.asset(a);
    assert_eq!(
        asset.base.owner,
        alice.pubkey(),
        "the NFT stays in the wallet"
    );
    let freeze = asset.plugin_list.freeze_delegate.unwrap();
    assert!(freeze.freeze_delegate.frozen);
    assert_eq!(
        freeze.base.authority,
        PluginAuthority::Address {
            address: w.config()
        }
        .into()
    );
    assert!(asset.plugin_list.burn_delegate.is_some());
    let attributes = asset
        .plugin_list
        .attributes
        .unwrap()
        .attributes
        .attribute_list;
    assert_eq!(attributes[0].key, "staked_at");
    assert_eq!(attributes[0].value, w.now().to_string());

    // Frozen: can't be transferred.
    let to = Keypair::new().pubkey();
    assert!(failed_with(w.transfer(&alice, a, to), "freeze_delegate.rs"));
    // Can't be staked twice: Core refuses a second FreezeDelegate (PluginAlreadyExists, 0xf).
    assert!(failed_with(w.stake(&alice, a), "custom program error: 0xf"));
}

#[test]
fn claim_rewards_keeps_the_nft_staked() {
    let mut w = World::new();
    let alice = w.user();
    let a = w.mint_nft(&alice);
    w.stake(&alice, a).unwrap();

    w.warp(DAY);
    w.claim(&alice, a).unwrap();
    assert_eq!(w.rewards(&alice), REWARDS_PER_DAY);
    assert!(w.is_frozen(a));
    assert_eq!(w.total_staked(), "1");

    // Rewards restart from the claim, not from the stake.
    w.warp(DAY / 2);
    w.claim(&alice, a).unwrap();
    assert_eq!(w.rewards(&alice), REWARDS_PER_DAY + REWARDS_PER_DAY / 2);
    assert!(w.is_frozen(a));
}

#[test]
fn unstake_pays_unfreezes_and_decrements() {
    let mut w = World::new();
    let alice = w.user();
    let a = w.mint_nft(&alice);
    w.stake(&alice, a).unwrap();
    w.warp(2 * DAY);

    w.unstake(&alice, a).unwrap();
    assert_eq!(w.rewards(&alice), 2 * REWARDS_PER_DAY);
    let asset = w.asset(a);
    assert!(asset.plugin_list.freeze_delegate.is_none());
    assert!(asset.plugin_list.burn_delegate.is_none());
    assert_eq!(w.total_staked(), "0");

    // Not staked any more: no rewards to claim.
    assert!(failed_with(w.claim(&alice, a), "NotStaked"));

    // Free to move, and can be staked again.
    let bob = w.user();
    w.transfer(&alice, a, bob.pubkey()).unwrap();
    w.stake(&bob, a).unwrap();
    assert_eq!(w.total_staked(), "1");
}

#[test]
fn burn_staked_nft_pays_the_bonus_and_burns() {
    let mut w = World::new();
    let alice = w.user();
    let a = w.mint_nft(&alice);
    let b = w.mint_nft(&alice);
    w.stake(&alice, a).unwrap();
    w.stake(&alice, b).unwrap();
    w.warp(DAY);

    w.burn(&alice, a).unwrap();
    assert_eq!(w.rewards(&alice), REWARDS_PER_DAY + BURN_BONUS);
    // Core leaves a 1-byte tombstone, like in week 1.
    assert_eq!(w.svm.get_account(&a).unwrap().data, vec![0]);
    assert_eq!(w.total_staked(), "1");

    // Only staked NFTs can be burned for the bonus.
    let c = w.mint_nft(&alice);
    assert!(failed_with(w.burn(&alice, c), "NotStaked"));
}

#[test]
fn only_the_owner_can_claim_unstake_or_burn() {
    let mut w = World::new();
    let (alice, mallory) = (w.user(), w.user());
    let a = w.mint_nft(&alice);
    w.stake(&alice, a).unwrap();
    w.warp(DAY);

    assert!(failed_with(w.claim(&mallory, a), "NotOwner"));
    assert!(failed_with(w.unstake(&mallory, a), "NotOwner"));
    assert!(failed_with(w.burn(&mallory, a), "NotOwner"));
    assert_eq!(w.rewards(&mallory), 0);
    assert!(w.is_frozen(a));
}

#[test]
fn oracle_blocks_transfers_outside_trading_hours() {
    let mut w = World::new();
    let (alice, bob, cranker) = (w.user(), w.user(), w.user());
    let a = w.mint_nft(&alice);

    // 10:00: allowed.
    w.transfer(&alice, a, bob.pubkey()).unwrap();

    // 20:00, after the crank: Core asks the oracle, which rejects.
    w.set_time(MIDNIGHT + 20 * HOUR);
    w.crank(&cranker).unwrap();
    assert_eq!(w.transfer_rule(), ValidationResult::Rejected);
    let rejected = w
        .transfer(&bob, a, alice.pubkey())
        .unwrap_err()
        .meta
        .logs
        .join("\n");
    assert!(rejected.contains("lifecycle.rs") && rejected.contains("Reject"));
    assert!(
        !rejected.contains("freeze_delegate"),
        "rejected by the oracle, not a freeze"
    );
    assert_eq!(w.asset(a).base.owner, bob.pubkey());

    // Next day 09:05, after the crank: allowed again.
    w.set_time(MIDNIGHT + DAY + 9 * HOUR + 300);
    w.crank(&cranker).unwrap();
    assert_eq!(w.transfer_rule(), ValidationResult::Pass);
    w.transfer(&bob, a, alice.pubkey()).unwrap();
}

#[test]
fn the_oracle_is_only_as_fresh_as_its_last_crank() {
    let mut w = World::new();
    let (alice, bob) = (w.user(), w.user());
    let a = w.mint_nft(&alice);

    // 20:00 but nobody cranked: the oracle still says Pass, so the transfer goes through.
    w.set_time(MIDNIGHT + 20 * HOUR);
    assert_eq!(w.transfer_rule(), ValidationResult::Pass);
    w.transfer(&alice, a, bob.pubkey()).unwrap();
}

#[test]
fn crank_is_paid_only_for_flipping_near_the_boundary() {
    let mut w = World::new();
    let cranker = w.user();
    w.svm.airdrop(&crank_vault(), 1_000_000_000).unwrap();
    let fee = 5_000;
    let balance = |w: &World| w.svm.get_balance(&cranker.pubkey()).unwrap();

    // 17:05: the state flips to Rejected, within 15 minutes of the close. Paid.
    w.set_time(MIDNIGHT + 17 * HOUR + 300);
    let before = balance(&w);
    w.crank(&cranker).unwrap();
    assert_eq!(balance(&w), before + CRANK_REWARD - fee);

    // Again: nothing changes, not paid.
    let before = balance(&w);
    w.crank(&cranker).unwrap();
    assert_eq!(balance(&w), before - fee);

    // Next day 09:40: the state flips, but 40 minutes late. Not paid.
    w.set_time(MIDNIGHT + DAY + 9 * HOUR + 40 * 60);
    let before = balance(&w);
    w.crank(&cranker).unwrap();
    assert_eq!(w.transfer_rule(), ValidationResult::Pass);
    assert_eq!(balance(&w), before - fee);
}
