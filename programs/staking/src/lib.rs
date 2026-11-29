//! Core NFT staking with Metaplex Core plugins.
//!
//! - Staked NFTs stay in the owner's wallet. Staking adds a FreezeDelegate (frozen) and a
//!   BurnDelegate, both with the config PDA as authority.
//! - Staking data lives on the NFT itself in an Attributes plugin (`staked_at`, `last_claim`).
//! - The collection carries a `total_staked` Attribute.
//! - The collection also has an Oracle plugin adapter that can reject transfers. A permissionless
//!   crank keeps the oracle in sync with trading hours (9:00-17:00 UTC).

use anchor_lang::{
    prelude::*,
    system_program::{transfer, Transfer},
};
use anchor_spl::{
    associated_token::AssociatedToken,
    token::{mint_to, Mint, MintTo, Token, TokenAccount},
};
use mpl_core::{
    accounts::BaseAssetV1,
    fetch_asset_plugin, fetch_collection_plugin,
    instructions::{
        AddPluginV1CpiBuilder, BurnV1CpiBuilder, CreateCollectionV2CpiBuilder, CreateV2CpiBuilder,
        RemovePluginV1CpiBuilder, TransferV1CpiBuilder, UpdateCollectionPluginV1CpiBuilder,
        UpdatePluginV1CpiBuilder,
    },
    types::{
        Attribute, Attributes, BurnDelegate, ExternalCheckResult, ExternalPluginAdapterInitInfo,
        FreezeDelegate, HookableLifecycleEvent, OracleInitInfo, Plugin, PluginAuthority,
        PluginAuthorityPair, PluginType, UpdateAuthority, ValidationResultsOffset,
    },
};

declare_id!("4oAFuD4jXTxuhuGSRtEE5jUU96Qvb7vARzih1xEfLTKk");

pub const SECONDS_PER_DAY: i64 = 86_400;
/// Transfers are allowed from 9:00 to 17:00 UTC.
pub const OPEN_HOUR: i64 = 9;
pub const CLOSE_HOUR: i64 = 17;
/// The crank is paid only within this many seconds after the market opens or closes.
pub const CRANK_WINDOW: i64 = 15 * 60;
pub const CRANK_REWARD: u64 = 1_000_000; // 0.001 SOL
/// Oracle check flag: the oracle can only reject (not approve) a transfer.
const CAN_REJECT: u32 = 0b100;

#[program]
pub mod staking {
    use super::*;

    /// Creates the collection (owned by the config PDA), the reward mint and the oracle.
    pub fn initialize(
        ctx: Context<Initialize>,
        name: String,
        uri: String,
        rewards_per_day: u64,
        burn_bonus: u64,
    ) -> Result<()> {
        let a = ctx.accounts;
        a.config.set_inner(Config {
            admin: a.admin.key(),
            collection: a.collection.key(),
            rewards_per_day,
            burn_bonus,
            bump: ctx.bumps.config,
            reward_mint_bump: ctx.bumps.reward_mint,
        });
        let now = Clock::get()?.unix_timestamp;
        a.oracle.set_inner(Oracle {
            validation: OracleValidation::V1 {
                create: ValidationResult::Pass,
                transfer: transfer_result(now),
                burn: ValidationResult::Pass,
                update: ValidationResult::Pass,
            },
            bump: ctx.bumps.oracle,
        });

        CreateCollectionV2CpiBuilder::new(&a.mpl_core_program)
            .collection(&a.collection)
            .update_authority(Some(&a.config.to_account_info()))
            .payer(&a.admin)
            .system_program(&a.system_program)
            .name(name)
            .uri(uri)
            .plugins(vec![PluginAuthorityPair {
                plugin: Plugin::Attributes(Attributes {
                    attribute_list: vec![attribute("total_staked", 0)],
                }),
                authority: None, // the collection's update authority: the config PDA
            }])
            .external_plugin_adapters(vec![ExternalPluginAdapterInitInfo::Oracle(
                OracleInitInfo {
                    base_address: a.oracle.key(),
                    init_plugin_authority: None,
                    lifecycle_checks: vec![(
                        HookableLifecycleEvent::Transfer,
                        ExternalCheckResult { flags: CAN_REJECT },
                    )],
                    base_address_config: None,
                    // The results start after the 8-byte Anchor discriminator.
                    results_offset: Some(ValidationResultsOffset::Anchor),
                },
            )])
            .invoke()?;
        Ok(())
    }

    /// Mints an NFT into the collection. The config PDA signs as the collection's authority.
    pub fn mint_nft(ctx: Context<MintNft>, name: String, uri: String) -> Result<()> {
        let a = &ctx.accounts;
        CreateV2CpiBuilder::new(&a.mpl_core_program)
            .asset(&a.asset)
            .collection(Some(&a.collection))
            .authority(Some(&a.config.to_account_info()))
            .payer(&a.owner)
            .owner(Some(&a.owner))
            .system_program(&a.system_program)
            .name(name)
            .uri(uri)
            .invoke_signed(&[&a.config.seeds()])?;
        Ok(())
    }

    pub fn stake(ctx: Context<StakeAction>) -> Result<()> {
        let a = &ctx.accounts;
        a.check_ownership()?;
        let now = Clock::get()?.unix_timestamp;

        // Owner-managed plugins: the owner signs, the config PDA becomes their authority.
        for plugin in [
            Plugin::FreezeDelegate(FreezeDelegate { frozen: true }),
            Plugin::BurnDelegate(BurnDelegate {}),
        ] {
            AddPluginV1CpiBuilder::new(&a.mpl_core_program)
                .asset(&a.asset)
                .collection(Some(&a.collection))
                .payer(&a.owner)
                .authority(Some(&a.owner))
                .system_program(&a.system_program)
                .plugin(plugin)
                .init_authority(PluginAuthority::Address {
                    address: a.config.key(),
                })
                .invoke()?;
        }
        a.set_asset_attributes(vec![
            attribute("staked_at", now),
            attribute("last_claim", now),
        ])?;
        a.add_to_total_staked(1)
    }

    /// Task 1.1: mint the rewards earned so far. The NFT stays staked and frozen.
    pub fn claim_rewards(ctx: Context<StakeAction>) -> Result<()> {
        let a = &ctx.accounts;
        a.check_ownership()?;
        a.pay_rewards(0)?;
        let staked_at = a.attribute("staked_at")?;
        a.set_asset_attributes(vec![
            attribute("staked_at", staked_at),
            attribute("last_claim", Clock::get()?.unix_timestamp),
        ])
    }

    pub fn unstake(ctx: Context<StakeAction>) -> Result<()> {
        let a = &ctx.accounts;
        a.check_ownership()?;
        a.pay_rewards(0)?;
        a.thaw()?;
        for plugin_type in [PluginType::FreezeDelegate, PluginType::BurnDelegate] {
            RemovePluginV1CpiBuilder::new(&a.mpl_core_program)
                .asset(&a.asset)
                .collection(Some(&a.collection))
                .payer(&a.owner)
                .authority(Some(&a.owner))
                .system_program(&a.system_program)
                .plugin_type(plugin_type)
                .invoke()?;
        }
        a.set_asset_attributes(vec![])?;
        a.add_to_total_staked(-1)
    }

    /// Task 1.2: burn the staked NFT for its pending rewards plus a one-time bonus. The config
    /// PDA burns it through the BurnDelegate, so it has to thaw it first.
    pub fn burn_staked_nft(ctx: Context<StakeAction>) -> Result<()> {
        let a = &ctx.accounts;
        a.check_ownership()?;
        a.pay_rewards(a.config.burn_bonus)?;
        a.thaw()?;
        BurnV1CpiBuilder::new(&a.mpl_core_program)
            .asset(&a.asset)
            .collection(Some(&a.collection))
            .payer(&a.owner)
            .authority(Some(&a.config.to_account_info()))
            .system_program(Some(&a.system_program))
            .invoke_signed(&[&a.config.seeds()])?;
        a.add_to_total_staked(-1)
    }

    /// Task 2: permissionless crank. Sets the oracle's Transfer result from the clock. The caller
    /// is paid only if the update flips the state and happens soon after the open or close.
    pub fn update_oracle(ctx: Context<UpdateOracle>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let new = transfer_result(now);
        let OracleValidation::V1 {
            transfer: current, ..
        } = &mut ctx.accounts.oracle.validation
        else {
            unreachable!("the oracle is created as V1");
        };
        if *current == new {
            return Ok(()); // nothing to do, and no reward
        }
        *current = new;

        let vault = &ctx.accounts.crank_vault;
        let rent = Rent::get()?.minimum_balance(0);
        if seconds_since_boundary(now) <= CRANK_WINDOW && vault.lamports() >= CRANK_REWARD + rent {
            let seeds: &[&[u8]] = &[b"crank_vault", &[ctx.bumps.crank_vault]];
            let accounts = Transfer {
                from: vault.to_account_info(),
                to: ctx.accounts.cranker.to_account_info(),
            };
            transfer(
                CpiContext::new_with_signer(System::id(), accounts, &[seeds]),
                CRANK_REWARD,
            )?;
        }
        Ok(())
    }

    /// Task 2: transfer an NFT. Core asks the oracle, which rejects outside trading hours.
    pub fn transfer_nft(ctx: Context<TransferNft>) -> Result<()> {
        let a = &ctx.accounts;
        TransferV1CpiBuilder::new(&a.mpl_core_program)
            .asset(&a.asset)
            .collection(Some(&a.collection))
            .payer(&a.owner)
            .authority(Some(&a.owner))
            .new_owner(&a.new_owner)
            .system_program(Some(&a.system_program))
            .add_remaining_account(&a.oracle.to_account_info(), false, false)
            .invoke()?;
        Ok(())
    }
}

fn attribute(key: &str, value: i64) -> Attribute {
    Attribute {
        key: key.into(),
        value: value.to_string(),
    }
}

/// Pass inside trading hours, Rejected outside.
pub fn transfer_result(now: i64) -> ValidationResult {
    let hour = now.rem_euclid(SECONDS_PER_DAY) / 3600;
    if (OPEN_HOUR..CLOSE_HOUR).contains(&hour) {
        ValidationResult::Pass
    } else {
        ValidationResult::Rejected
    }
}

/// Seconds since the most recent open or close.
pub fn seconds_since_boundary(now: i64) -> i64 {
    let t = now.rem_euclid(SECONDS_PER_DAY);
    let (open, close) = (OPEN_HOUR * 3600, CLOSE_HOUR * 3600);
    if t >= close {
        t - close
    } else if t >= open {
        t - open
    } else {
        t + SECONDS_PER_DAY - close
    }
}

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    pub collection: Pubkey,
    /// Reward tokens (base units) per staked NFT per day.
    pub rewards_per_day: u64,
    pub burn_bonus: u64,
    pub bump: u8,
    pub reward_mint_bump: u8,
}

impl Config {
    fn seeds(&self) -> [&[u8]; 3] {
        [
            b"config",
            self.collection.as_ref(),
            std::slice::from_ref(&self.bump),
        ]
    }
}

/// The account Core reads for the Oracle plugin. After the 8-byte discriminator, the layout is
/// exactly mpl-core's `OracleValidation`, so the plugin uses `ValidationResultsOffset::Anchor`.
#[account]
#[derive(InitSpace)]
pub struct Oracle {
    pub validation: OracleValidation,
    pub bump: u8,
}

/// Same Borsh layout as `mpl_core::types::OracleValidation`.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub enum OracleValidation {
    Uninitialized,
    V1 {
        create: ValidationResult,
        transfer: ValidationResult,
        burn: ValidationResult,
        update: ValidationResult,
    },
}

/// Same Borsh layout as `mpl_core::types::ExternalValidationResult`.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub enum ValidationResult {
    Approved,
    Rejected,
    Pass,
}

#[error_code]
pub enum StakingError {
    #[msg("The signer doesn't own this NFT")]
    NotOwner,
    #[msg("The NFT isn't in this collection")]
    WrongCollection,
    #[msg("The NFT isn't staked")]
    NotStaked,
    #[msg("Bad staking attribute")]
    BadAttribute,
}

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(mut)]
    pub collection: Signer<'info>,
    #[account(
        init,
        payer = admin,
        space = 8 + Config::INIT_SPACE,
        seeds = [b"config", collection.key().as_ref()],
        bump,
    )]
    pub config: Account<'info, Config>,
    #[account(
        init,
        payer = admin,
        seeds = [b"rewards", config.key().as_ref()],
        bump,
        mint::decimals = 6,
        mint::authority = config,
    )]
    pub reward_mint: Account<'info, Mint>,
    #[account(
        init,
        payer = admin,
        space = 8 + Oracle::INIT_SPACE,
        seeds = [b"oracle"],
        bump,
    )]
    pub oracle: Account<'info, Oracle>,
    /// CHECK: checked by address
    #[account(address = mpl_core::ID)]
    pub mpl_core_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct MintNft<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut)]
    pub asset: Signer<'info>,
    /// CHECK: checked by Core, and by the config seeds
    #[account(mut)]
    pub collection: UncheckedAccount<'info>,
    #[account(seeds = [b"config", collection.key().as_ref()], bump = config.bump)]
    pub config: Account<'info, Config>,
    /// CHECK: checked by address
    #[account(address = mpl_core::ID)]
    pub mpl_core_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

/// Shared by stake, claim_rewards, unstake and burn_staked_nft.
#[derive(Accounts)]
pub struct StakeAction<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    /// CHECK: deserialized and checked in check_ownership; Core checks it too
    #[account(mut)]
    pub asset: UncheckedAccount<'info>,
    /// CHECK: checked by the config seeds and by Core
    #[account(mut)]
    pub collection: UncheckedAccount<'info>,
    #[account(seeds = [b"config", collection.key().as_ref()], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [b"rewards", config.key().as_ref()], bump = config.reward_mint_bump)]
    pub reward_mint: Account<'info, Mint>,
    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = reward_mint,
        associated_token::authority = owner,
    )]
    pub owner_rewards: Account<'info, TokenAccount>,
    /// CHECK: checked by address
    #[account(address = mpl_core::ID)]
    pub mpl_core_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

impl<'info> StakeAction<'info> {
    fn check_ownership(&self) -> Result<()> {
        let asset = BaseAssetV1::from_bytes(&self.asset.data.borrow())?;
        require_keys_eq!(asset.owner, self.owner.key(), StakingError::NotOwner);
        require!(
            asset.update_authority == UpdateAuthority::Collection(self.collection.key()),
            StakingError::WrongCollection
        );
        Ok(())
    }

    /// Reads a numeric staking attribute from the NFT.
    fn attribute(&self, key: &str) -> Result<i64> {
        let (_, attributes, _) =
            fetch_asset_plugin::<Attributes>(&self.asset.to_account_info(), PluginType::Attributes)
                .map_err(|_| StakingError::NotStaked)?;
        let value = attributes
            .attribute_list
            .iter()
            .find(|a| a.key == key)
            .ok_or(StakingError::NotStaked)?;
        value
            .value
            .parse()
            .map_err(|_| StakingError::BadAttribute.into())
    }

    /// Mints the rewards earned since `last_claim`, plus `bonus`.
    fn pay_rewards(&self, bonus: u64) -> Result<()> {
        let elapsed = Clock::get()?.unix_timestamp - self.attribute("last_claim")?;
        let earned = (elapsed.max(0) as u128 * self.config.rewards_per_day as u128
            / SECONDS_PER_DAY as u128) as u64;
        let amount = earned + bonus;
        if amount == 0 {
            return Ok(());
        }
        let accounts = MintTo {
            mint: self.reward_mint.to_account_info(),
            to: self.owner_rewards.to_account_info(),
            authority: self.config.to_account_info(),
        };
        mint_to(
            CpiContext::new_with_signer(
                self.token_program.key(),
                accounts,
                &[&self.config.seeds()],
            ),
            amount,
        )
    }

    /// Unfreezes the NFT. Only the config PDA (the FreezeDelegate authority) can do this.
    fn thaw(&self) -> Result<()> {
        UpdatePluginV1CpiBuilder::new(&self.mpl_core_program)
            .asset(&self.asset)
            .collection(Some(&self.collection))
            .payer(&self.owner)
            .authority(Some(&self.config.to_account_info()))
            .system_program(&self.system_program)
            .plugin(Plugin::FreezeDelegate(FreezeDelegate { frozen: false }))
            .invoke_signed(&[&self.config.seeds()])?;
        Ok(())
    }

    /// Writes the NFT's Attributes plugin, adding it the first time. Attributes are managed by
    /// the update authority, which for an NFT in the collection is the config PDA.
    fn set_asset_attributes(&self, attribute_list: Vec<Attribute>) -> Result<()> {
        let plugin = Plugin::Attributes(Attributes { attribute_list });
        let exists =
            fetch_asset_plugin::<Attributes>(&self.asset.to_account_info(), PluginType::Attributes)
                .is_ok();
        if exists {
            UpdatePluginV1CpiBuilder::new(&self.mpl_core_program)
                .asset(&self.asset)
                .collection(Some(&self.collection))
                .payer(&self.owner)
                .authority(Some(&self.config.to_account_info()))
                .system_program(&self.system_program)
                .plugin(plugin)
                .invoke_signed(&[&self.config.seeds()])?;
        } else {
            AddPluginV1CpiBuilder::new(&self.mpl_core_program)
                .asset(&self.asset)
                .collection(Some(&self.collection))
                .payer(&self.owner)
                .authority(Some(&self.config.to_account_info()))
                .system_program(&self.system_program)
                .plugin(plugin)
                .invoke_signed(&[&self.config.seeds()])?;
        }
        Ok(())
    }

    /// Task 1.3: the collection's `total_staked` Attribute.
    fn add_to_total_staked(&self, delta: i64) -> Result<()> {
        let (_, attributes, _) = fetch_collection_plugin::<Attributes>(
            &self.collection.to_account_info(),
            PluginType::Attributes,
        )?;
        let mut list = attributes.attribute_list;
        let total = list
            .iter_mut()
            .find(|a| a.key == "total_staked")
            .ok_or(StakingError::BadAttribute)?;
        let value: i64 = total
            .value
            .parse()
            .map_err(|_| StakingError::BadAttribute)?;
        total.value = (value + delta).to_string();

        UpdateCollectionPluginV1CpiBuilder::new(&self.mpl_core_program)
            .collection(&self.collection)
            .payer(&self.owner)
            .authority(Some(&self.config.to_account_info()))
            .system_program(&self.system_program)
            .plugin(Plugin::Attributes(Attributes {
                attribute_list: list,
            }))
            .invoke_signed(&[&self.config.seeds()])?;
        Ok(())
    }
}

#[derive(Accounts)]
pub struct UpdateOracle<'info> {
    #[account(mut)]
    pub cranker: Signer<'info>,
    #[account(mut, seeds = [b"oracle"], bump = oracle.bump)]
    pub oracle: Account<'info, Oracle>,
    #[account(mut, seeds = [b"crank_vault"], bump)]
    pub crank_vault: SystemAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct TransferNft<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    /// CHECK: checked by Core
    #[account(mut)]
    pub asset: UncheckedAccount<'info>,
    /// CHECK: checked by Core
    pub collection: UncheckedAccount<'info>,
    /// CHECK: any account can receive an NFT
    pub new_owner: UncheckedAccount<'info>,
    #[account(seeds = [b"oracle"], bump = oracle.bump)]
    pub oracle: Account<'info, Oracle>,
    /// CHECK: checked by address
    #[account(address = mpl_core::ID)]
    pub mpl_core_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}
