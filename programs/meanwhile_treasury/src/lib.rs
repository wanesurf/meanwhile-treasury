//! Meanwhile Treasury — oracle-attested $CASHBACK buy-and-burn.
//!
//! One job, fully public on Solana: convert attested advertiser revenue into
//! permanent $CASHBACK supply reduction, with no trusted operator in the money
//! path.
//!
//! Switchboard oracles independently fetch `/v1/oracle/revenue` and sign
//! `total_completed_settled_cents` — the cumulative settled advertiser spend
//! over *completed* campaigns. The figure is monotonic (a campaign contributes
//! 0 until it completes, then its final amount forever), so a stale or replayed
//! quote can only under-authorize. Anyone submits the Switchboard Ed25519 quote
//! plus `crank_buyback` in one transaction; the program verifies the oracle
//! signatures via Switchboard's QuoteVerifier against the pinned queue + feed
//! id, caps lifetime spend at `attested_cents * buyback_bps`, rate-limits the
//! crank (tranche + cooldown), enforces a reserve-based price floor on the
//! pinned pump.fun pool, then swaps USDC -> $CASHBACK and burns it atomically.
//!
//! Per-campaign attribution is a deterministic off-chain join (FIFO by campaign
//! completion) rendered on the transparency page — no per-campaign on-chain
//! state, no epochs, no Merkle roots.
//!
//! Money units: USD is tracked in **cents** (matching the Postgres ledger). USDC
//! token amounts are tracked in **base units** (6 decimals), i.e. 1 cent =
//! 10_000 base units. See `budget_base_units_from_cents`.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::solana_program::program::invoke_signed;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::{Mint, Token, TokenAccount};
use anchor_spl::token_interface::{
    burn, Burn, Mint as MintInterface, TokenAccount as TokenAccountInterface, TokenInterface,
};
use switchboard_on_demand::{Instructions, QuoteVerifier, SlotHashes};

declare_id!("GZoRrzqnSor9tQMB1VsZa2hyFPVnzBGvWtSCLQqqvuBN");

/// Basis-point denominator (100% = 10_000 bps).
pub const BPS_DENOMINATOR: u64 = 10_000;

/// USDC has 6 decimals, so 1 USD cent = 1e6 / 100 = 10_000 base units.
pub const USDC_BASE_UNITS_PER_CENT: u64 = 10_000;

/// Switchboard quote feed values are i128s scaled by 10^18. The revenue feed
/// resolves to an integer cent count, so the raw value must divide exactly —
/// anything else means a misconfigured feed and the crank fails closed.
pub const SWITCHBOARD_QUOTE_SCALE: i128 = 1_000_000_000_000_000_000;

/// Fee ceiling assumed when computing the crank's price floor from pool
/// reserves (PumpSwap lp + protocol + creator fees are ~55bps today; 100bps
/// keeps the floor conservative if fees change).
pub const POOL_FEE_CEILING_BPS: u128 = 100;
pub const PUMPSWAP_FEE_PROGRAM_ID: Pubkey = pubkey!("pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ");

pub const TREASURY_SEED: &[u8] = b"treasury";
pub const BUYBACK_SEED: &[u8] = b"buyback";
pub const ORACLE_CONFIG_SEED: &[u8] = b"oracle_config";

#[program]
pub mod meanwhile_treasury {
    use super::*;

    /// One-time setup. Creates the treasury config plus the program-owned USDC
    /// and $CASHBACK vaults (associated token accounts whose authority is the
    /// treasury PDA). `swap_program` pins the only AMM the buyback may CPI into
    /// (the pump.fun / PumpSwap program on mainnet).
    pub fn initialize(
        ctx: Context<Initialize>,
        buyback_bps: u16,
        swap_program: Pubkey,
    ) -> Result<()> {
        require!(
            (buyback_bps as u64) <= BPS_DENOMINATOR,
            TreasuryError::InvalidBps
        );

        let treasury = &mut ctx.accounts.treasury;
        treasury.authority = ctx.accounts.authority.key();
        treasury.usdc_mint = ctx.accounts.usdc_mint.key();
        treasury.cashback_mint = ctx.accounts.cashback_mint.key();
        treasury.usdc_vault = ctx.accounts.usdc_vault.key();
        treasury.cashback_vault = ctx.accounts.cashback_vault.key();
        treasury.swap_program = swap_program;
        treasury.buyback_bps = buyback_bps;
        treasury.buyback_count = 0;
        treasury.total_spent_base_units = 0;
        treasury.total_cashback_bought = 0;
        treasury.total_cashback_burned = 0;
        treasury.bump = ctx.bumps.treasury;

        emit!(TreasuryInitialized {
            authority: treasury.authority,
            usdc_mint: treasury.usdc_mint,
            cashback_mint: treasury.cashback_mint,
            swap_program,
            buyback_bps,
        });
        Ok(())
    }

    /// Authority-only manual burn of any $CASHBACK held in the vault (e.g. a
    /// residual balance acquired outside a buyback). Burns are irreversible.
    pub fn burn_cashback(ctx: Context<BurnCashback>, amount: u64) -> Result<()> {
        require!(amount > 0, TreasuryError::ZeroAmount);
        require!(
            ctx.accounts.cashback_vault.amount >= amount,
            TreasuryError::InsufficientVaultBalance
        );

        let bump = ctx.accounts.treasury.bump;
        let signer_seeds: &[&[&[u8]]] = &[&[TREASURY_SEED, &[bump]]];
        burn_cashback_tokens(
            &ctx.accounts.token_program.to_account_info(),
            &ctx.accounts.cashback_mint.to_account_info(),
            &ctx.accounts.cashback_vault.to_account_info(),
            &ctx.accounts.treasury.to_account_info(),
            amount,
            signer_seeds,
        )?;

        let treasury = &mut ctx.accounts.treasury;
        treasury.total_cashback_burned = treasury
            .total_cashback_burned
            .checked_add(amount as u128)
            .ok_or(TreasuryError::MathOverflow)?;

        emit!(CashbackBurned {
            amount,
            total_burned: treasury.total_cashback_burned,
        });
        Ok(())
    }

    /// Authority-only config updates. Any `None` field is left unchanged.
    pub fn update_config(
        ctx: Context<UpdateConfig>,
        new_authority: Option<Pubkey>,
        new_buyback_bps: Option<u16>,
        new_swap_program: Option<Pubkey>,
    ) -> Result<()> {
        let treasury = &mut ctx.accounts.treasury;
        if let Some(bps) = new_buyback_bps {
            require!((bps as u64) <= BPS_DENOMINATOR, TreasuryError::InvalidBps);
            treasury.buyback_bps = bps;
        }
        if let Some(program) = new_swap_program {
            treasury.swap_program = program;
        }
        if let Some(authority) = new_authority {
            treasury.authority = authority;
        }
        emit!(ConfigUpdated {
            authority: treasury.authority,
            buyback_bps: treasury.buyback_bps,
            swap_program: treasury.swap_program,
        });
        Ok(())
    }

    /// Authority-only. Pins everything the permissionless crank trusts: the
    /// Switchboard queue, the revenue feed id (hash of the stored job
    /// definition — URL + JSON path — so the attested value's provenance is
    /// verifiable), the canonical PumpSwap pool the price floor is computed
    /// from, and the crank's rate limits. Creates the config PDA on first call,
    /// updates it afterwards.
    pub fn configure_oracle(
        ctx: Context<ConfigureOracle>,
        switchboard_queue: Pubkey,
        revenue_feed_id: [u8; 32],
        pool: Pubkey,
        max_quote_age_slots: u64,
        max_slippage_bps: u16,
        max_tranche_base_units: u64,
        crank_cooldown_slots: u64,
    ) -> Result<()> {
        require!(
            (max_slippage_bps as u64) < BPS_DENOMINATOR,
            TreasuryError::InvalidBps
        );
        require!(max_quote_age_slots > 0, TreasuryError::ZeroAmount);
        require!(max_tranche_base_units > 0, TreasuryError::ZeroAmount);
        require!(
            revenue_feed_id != [0u8; 32],
            TreasuryError::OracleNotConfigured
        );

        let config = &mut ctx.accounts.oracle_config;
        config.switchboard_queue = switchboard_queue;
        config.revenue_feed_id = revenue_feed_id;
        config.pool = pool;
        config.max_quote_age_slots = max_quote_age_slots;
        config.max_slippage_bps = max_slippage_bps;
        config.max_tranche_base_units = max_tranche_base_units;
        config.crank_cooldown_slots = crank_cooldown_slots;
        config.bump = ctx.bumps.oracle_config;

        emit!(OracleConfigured {
            switchboard_queue,
            revenue_feed_id,
            pool,
            max_quote_age_slots,
            max_slippage_bps,
            max_tranche_base_units,
            crank_cooldown_slots,
        });
        Ok(())
    }

    /// Permissionless buy-and-burn, authorized by a Switchboard-attested revenue
    /// figure instead of the treasury authority. Anyone may submit this in the
    /// same transaction as the Switchboard Ed25519 quote instruction; the program
    /// then:
    ///
    /// 1. verifies the quote against the pinned queue and feed id with a
    ///    max-age bound ("signed by Switchboard" — the standard QuoteVerifier
    ///    machinery, nothing hand-rolled);
    /// 2. converts the attested cumulative revenue (integer USD cents, monotonic
    ///    because completed campaigns only) into the lifetime spend cap
    ///    `attested_cents * buyback_bps` USDC base units, and requires this
    ///    swap's ceiling to fit inside `cap - total_spent` — so a stale or
    ///    replayed quote can only under-authorize;
    /// 3. rate-limits the public crank (per-crank tranche cap + slot cooldown)
    ///    and enforces a price floor derived from the pinned pool's reserves,
    ///    so a hostile cranker cannot dump the budget into a manipulated price;
    /// 4. swaps, burns atomically, and writes a `BuybackRecord` carrying the
    ///    attested total for the transparency page to join against campaigns.
    pub fn crank_buyback(
        ctx: Context<CrankBuyback>,
        base_amount_out: u64,
        max_quote_amount_in: u64,
    ) -> Result<()> {
        require!(base_amount_out > 0, TreasuryError::ZeroAmount);
        require!(max_quote_amount_in > 0, TreasuryError::ZeroAmount);

        let clock = Clock::get()?;
        let bump = ctx.accounts.treasury.bump;

        // Rate limit: one crank per cooldown window, bounded tranche per crank.
        {
            let config = &ctx.accounts.oracle_config;
            if config.last_crank_slot > 0 {
                require!(
                    clock.slot
                        >= config
                            .last_crank_slot
                            .saturating_add(config.crank_cooldown_slots),
                    TreasuryError::CrankCooldownActive
                );
            }
            require!(
                max_quote_amount_in <= config.max_tranche_base_units,
                TreasuryError::TrancheExceeded
            );
        }

        // 1. Verify the oracle quote instruction at index 0: Ed25519 signature,
        // queue signer membership, signed slothash, and staleness checks all live
        // inside Switchboard's QuoteVerifier. Then pick out the pinned revenue
        // feed and insist on an exact integer cent count.
        let attested_cents: u64 = {
            let config = &ctx.accounts.oracle_config;
            let mut verifier = QuoteVerifier::new();
            verifier
                .queue(ctx.accounts.queue.to_account_info())
                .slothash_sysvar(ctx.accounts.slothashes.to_account_info())
                .ix_sysvar(ctx.accounts.instructions.to_account_info())
                .clock_slot(clock.slot)
                .max_age(config.max_quote_age_slots);

            let quote = verifier
                .verify_instruction_at(0)
                .map_err(|_| TreasuryError::InvalidOracleQuote)?;

            let feed = quote
                .feeds()
                .iter()
                .find(|feed| feed.feed_id() == &config.revenue_feed_id)
                .ok_or(TreasuryError::OracleFeedMismatch)?;
            let raw = feed.feed_value();
            require!(raw >= 0, TreasuryError::InvalidOracleValue);
            require!(
                raw % SWITCHBOARD_QUOTE_SCALE == 0,
                TreasuryError::InvalidOracleValue
            );
            u64::try_from(raw / SWITCHBOARD_QUOTE_SCALE).map_err(|_| TreasuryError::MathOverflow)?
        };

        // 2. Lifetime cap from the attestation. total_spent is shared with the
        // authority path, so the two paths can never double-spend the budget.
        let cap_base_units =
            budget_base_units_from_cents(attested_cents, ctx.accounts.treasury.buyback_bps)?
                as u128;
        let available = cap_base_units.saturating_sub(ctx.accounts.treasury.total_spent_base_units);
        require!(
            (max_quote_amount_in as u128) <= available,
            TreasuryError::BudgetExceeded
        );
        require!(
            ctx.accounts.usdc_vault.amount >= max_quote_amount_in,
            TreasuryError::InsufficientVaultBalance
        );

        // 3. Price floor from the pinned pool's live reserves: constant-product
        // expectation minus a fee ceiling minus the configured slippage bound.
        // The cranker chooses `base_amount_out`, but it may not sit below this
        // floor, and the swap must actually deliver >= base_amount_out or the
        // whole instruction reverts.
        {
            let config = &ctx.accounts.oracle_config;
            let base_reserve = ctx.accounts.pool_base_token_account.amount as u128;
            let quote_reserve = ctx.accounts.pool_quote_token_account.amount as u128;
            require!(
                base_reserve > 0 && quote_reserve > 0,
                TreasuryError::PriceFloorNotMet
            );
            let quote_net = (max_quote_amount_in as u128)
                .checked_mul(BPS_DENOMINATOR as u128 - POOL_FEE_CEILING_BPS)
                .ok_or(TreasuryError::MathOverflow)?
                / BPS_DENOMINATOR as u128;
            let expected_out = base_reserve
                .checked_mul(quote_net)
                .ok_or(TreasuryError::MathOverflow)?
                / quote_reserve
                    .checked_add(quote_net)
                    .ok_or(TreasuryError::MathOverflow)?;
            let floor = expected_out
                .checked_mul(BPS_DENOMINATOR as u128 - config.max_slippage_bps as u128)
                .ok_or(TreasuryError::MathOverflow)?
                / BPS_DENOMINATOR as u128;
            require!(
                (base_amount_out as u128) >= floor,
                TreasuryError::PriceFloorNotMet
            );
        }

        // Pin the CPI target to the configured AMM program (PumpSwap on mainnet).
        require_keys_eq!(
            ctx.accounts.swap_program.key(),
            ctx.accounts.treasury.swap_program,
            TreasuryError::UnauthorizedSwapProgram
        );

        // 4. Swap + burn atomically, identical to the authority path.
        let outcome = swap_and_burn(
            pumpswap::BuyAccounts {
                pool: ctx.accounts.pool.to_account_info(),
                user: ctx.accounts.treasury.to_account_info(),
                global_config: ctx.accounts.global_config.to_account_info(),
                base_mint: ctx.accounts.base_mint.to_account_info(),
                quote_mint: ctx.accounts.quote_mint.to_account_info(),
                user_base_token_account: ctx.accounts.cashback_vault.to_account_info(),
                user_quote_token_account: ctx.accounts.usdc_vault.to_account_info(),
                pool_base_token_account: ctx.accounts.pool_base_token_account.to_account_info(),
                pool_quote_token_account: ctx.accounts.pool_quote_token_account.to_account_info(),
                protocol_fee_recipient: ctx.accounts.protocol_fee_recipient.to_account_info(),
                protocol_fee_recipient_token_account: ctx
                    .accounts
                    .protocol_fee_recipient_token_account
                    .to_account_info(),
                base_token_program: ctx.accounts.base_token_program.to_account_info(),
                quote_token_program: ctx.accounts.quote_token_program.to_account_info(),
                system_program: ctx.accounts.system_program.to_account_info(),
                associated_token_program: ctx.accounts.associated_token_program.to_account_info(),
                event_authority: ctx.accounts.event_authority.to_account_info(),
                program: ctx.accounts.swap_program.to_account_info(),
                coin_creator_vault_ata: ctx.accounts.coin_creator_vault_ata.to_account_info(),
                coin_creator_vault_authority: ctx
                    .accounts
                    .coin_creator_vault_authority
                    .to_account_info(),
                global_volume_accumulator: ctx.accounts.global_volume_accumulator.to_account_info(),
                user_volume_accumulator: ctx.accounts.user_volume_accumulator.to_account_info(),
                fee_config: ctx.accounts.fee_config.to_account_info(),
                fee_program: ctx.accounts.fee_program.to_account_info(),
                pool_v2: ctx.accounts.pool_v2.to_account_info(),
                buyback_fee_recipient: ctx.accounts.buyback_fee_recipient.to_account_info(),
                buyback_fee_recipient_token_account: ctx
                    .accounts
                    .buyback_fee_recipient_token_account
                    .to_account_info(),
            },
            &mut ctx.accounts.usdc_vault,
            &mut ctx.accounts.cashback_vault,
            bump,
            base_amount_out,
            max_quote_amount_in,
        )?;

        let index = ctx.accounts.treasury.buyback_count;
        let treasury = &mut ctx.accounts.treasury;
        treasury.apply_buyback(&outcome)?;

        let config = &mut ctx.accounts.oracle_config;
        config.last_crank_slot = clock.slot;
        config.last_attested_total_cents = attested_cents;

        let record = &mut ctx.accounts.buyback;
        record.index = index;
        record.usdc_in = outcome.usdc_spent;
        record.cashback_out = outcome.cashback_received;
        record.cashback_burned = outcome.cashback_burned;
        record.attested_total_cents = attested_cents;
        record.cranked_by = ctx.accounts.cranker.key();
        record.executed_at = clock.unix_timestamp;
        record.executed_slot = clock.slot;
        record.bump = ctx.bumps.buyback;

        emit!(BuybackCranked {
            index,
            usdc_in: outcome.usdc_spent,
            cashback_out: outcome.cashback_received,
            cashback_burned: outcome.cashback_burned,
            attested_total_cents: attested_cents,
            cranked_by: record.cranked_by,
            executed_slot: record.executed_slot,
        });
        Ok(())
    }
}

/// Converts a USD-cent revenue figure and a bps rate into a USDC base-unit budget.
/// `cents * bps / 10_000` gives budget cents; `* 10_000` converts cents -> base
/// units. The two 10_000s cancel, so the result is simply `cents * bps`, computed
/// in u128 to avoid overflow before the final fit into u64.
fn budget_base_units_from_cents(gross_revenue_cents: u64, buyback_bps: u16) -> Result<u64> {
    let budget_cents = (gross_revenue_cents as u128)
        .checked_mul(buyback_bps as u128)
        .ok_or(TreasuryError::MathOverflow)?
        / BPS_DENOMINATOR as u128;
    let base_units = budget_cents
        .checked_mul(USDC_BASE_UNITS_PER_CENT as u128)
        .ok_or(TreasuryError::MathOverflow)?;
    u64::try_from(base_units).map_err(|_| TreasuryError::MathOverflow.into())
}

/// What one buy-and-burn actually did, measured from vault balance deltas.
pub struct SwapOutcome {
    pub usdc_spent: u64,
    pub cashback_received: u64,
    pub cashback_burned: u64,
}

/// The buy-and-burn core shared by the authority keeper (`execute_buyback`) and
/// the permissionless oracle crank (`crank_buyback`): CPI into PumpSwap signed
/// by the treasury PDA, re-read both vaults to measure what the swap actually
/// did, assert the ceiling/minimum, then burn every received $CASHBACK
/// atomically. Even a hostile pool can only take <= `max_quote_amount_in` and
/// must deliver >= `base_amount_out` into our vault, or everything reverts.
fn swap_and_burn<'info>(
    accounts: pumpswap::BuyAccounts<'info>,
    usdc_vault: &mut Account<'info, TokenAccount>,
    cashback_vault: &mut InterfaceAccount<'info, TokenAccountInterface>,
    treasury_bump: u8,
    base_amount_out: u64,
    max_quote_amount_in: u64,
) -> Result<SwapOutcome> {
    let usdc_before = usdc_vault.amount;
    let cashback_before = cashback_vault.amount;

    // Cheap AccountInfo clones for the burn, taken before `buy` consumes the struct.
    let base_token_program = accounts.base_token_program.clone();
    let base_mint = accounts.base_mint.clone();
    let vault_info = accounts.user_base_token_account.clone();
    let treasury_info = accounts.user.clone();

    let signer_seeds: &[&[&[u8]]] = &[&[TREASURY_SEED, &[treasury_bump]]];
    pumpswap::buy(accounts, base_amount_out, max_quote_amount_in, signer_seeds)?;

    usdc_vault.reload()?;
    cashback_vault.reload()?;
    let usdc_spent = usdc_before
        .checked_sub(usdc_vault.amount)
        .ok_or(TreasuryError::VaultBalanceIncreased)?;
    let cashback_received = cashback_vault
        .amount
        .checked_sub(cashback_before)
        .ok_or(TreasuryError::NothingReceived)?;

    require!(
        usdc_spent <= max_quote_amount_in,
        TreasuryError::SpentTooMuch
    );
    require!(
        cashback_received >= base_amount_out,
        TreasuryError::SlippageExceeded
    );
    require!(cashback_received > 0, TreasuryError::NothingReceived);

    burn_cashback_tokens(
        &base_token_program,
        &base_mint,
        &vault_info,
        &treasury_info,
        cashback_received,
        signer_seeds,
    )?;

    Ok(SwapOutcome {
        usdc_spent,
        cashback_received,
        cashback_burned: cashback_received,
    })
}

impl Treasury {
    /// Folds one buyback's measured outcome into the cumulative counters.
    fn apply_buyback(&mut self, outcome: &SwapOutcome) -> Result<()> {
        self.total_spent_base_units = self
            .total_spent_base_units
            .checked_add(outcome.usdc_spent as u128)
            .ok_or(TreasuryError::MathOverflow)?;
        self.total_cashback_bought = self
            .total_cashback_bought
            .checked_add(outcome.cashback_received as u128)
            .ok_or(TreasuryError::MathOverflow)?;
        self.total_cashback_burned = self
            .total_cashback_burned
            .checked_add(outcome.cashback_burned as u128)
            .ok_or(TreasuryError::MathOverflow)?;
        self.buyback_count = self
            .buyback_count
            .checked_add(1)
            .ok_or(TreasuryError::MathOverflow)?;
        Ok(())
    }
}

/// Burns `amount` $CASHBACK from a program-owned token account, signed by the
/// treasury PDA. Used by both the atomic buy-and-burn and the manual burn.
fn burn_cashback_tokens<'info>(
    token_program: &AccountInfo<'info>,
    mint: &AccountInfo<'info>,
    from: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    amount: u64,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    let cpi_ctx = CpiContext::new_with_signer(
        token_program.clone(),
        Burn {
            mint: mint.clone(),
            from: from.clone(),
            authority: authority.clone(),
        },
        signer_seeds,
    );
    burn(cpi_ctx, amount)
}

/// PumpSwap (pump.fun AMM) CPI. The program builds and signs the `buy`
/// instruction itself — no instruction bytes ever come from off-chain.
///
/// Verified against the pump-swap-sdk IDL: `buy` takes `base_amount_out`,
/// `max_quote_amount_in`, `track_volume`, 23 primary accounts, and buyback-fee
/// remaining accounts for the pinned non-cashback/non-creator pool. The mainnet
/// program id is `pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA`; re-verify the
/// layout against the live IDL before mainnet, since PumpSwap has versioned its
/// account list before.
mod pumpswap {
    use super::*;

    /// Anchor discriminator for `buy`: `sha256("global:buy")[..8]`.
    pub const BUY_DISCRIMINATOR: [u8; 8] = [102, 6, 61, 18, 1, 218, 235, 234];
    const POOL_COIN_CREATOR_OFFSET: usize = 8 + 1 + 2 + 32 + 32 + 32 + 32 + 32 + 32 + 8;
    const POOL_IS_CASHBACK_OFFSET: usize = POOL_COIN_CREATOR_OFFSET + 32 + 1;

    /// Owned account infos (cheap clones) for the `buy` CPI, in struct form to
    /// keep the call site readable. Field order is independent of CPI order.
    pub struct BuyAccounts<'info> {
        pub pool: AccountInfo<'info>,
        pub user: AccountInfo<'info>,
        pub global_config: AccountInfo<'info>,
        pub base_mint: AccountInfo<'info>,
        pub quote_mint: AccountInfo<'info>,
        pub user_base_token_account: AccountInfo<'info>,
        pub user_quote_token_account: AccountInfo<'info>,
        pub pool_base_token_account: AccountInfo<'info>,
        pub pool_quote_token_account: AccountInfo<'info>,
        pub protocol_fee_recipient: AccountInfo<'info>,
        pub protocol_fee_recipient_token_account: AccountInfo<'info>,
        pub base_token_program: AccountInfo<'info>,
        pub quote_token_program: AccountInfo<'info>,
        pub system_program: AccountInfo<'info>,
        pub associated_token_program: AccountInfo<'info>,
        pub event_authority: AccountInfo<'info>,
        pub program: AccountInfo<'info>,
        pub coin_creator_vault_ata: AccountInfo<'info>,
        pub coin_creator_vault_authority: AccountInfo<'info>,
        pub global_volume_accumulator: AccountInfo<'info>,
        pub user_volume_accumulator: AccountInfo<'info>,
        pub fee_config: AccountInfo<'info>,
        pub fee_program: AccountInfo<'info>,
        // Coin-creator pools require the pool-v2 PDA as the first buyback
        // remaining account. Derived by the keeper as PDA(["pool-v2", base_mint]).
        pub pool_v2: AccountInfo<'info>,
        pub buyback_fee_recipient: AccountInfo<'info>,
        pub buyback_fee_recipient_token_account: AccountInfo<'info>,
    }

    /// Buys `base_amount_out` of the base token (e.g. $CASHBACK) for at most
    /// `max_quote_amount_in` of the quote token (USDC), signing as `user` (the
    /// treasury PDA) via `signer_seeds`.
    pub fn buy(
        accounts: BuyAccounts,
        base_amount_out: u64,
        max_quote_amount_in: u64,
        signer_seeds: &[&[&[u8]]],
    ) -> Result<()> {
        let mut data = Vec::with_capacity(25);
        data.extend_from_slice(&BUY_DISCRIMINATOR);
        data.extend_from_slice(&base_amount_out.to_le_bytes());
        data.extend_from_slice(&max_quote_amount_in.to_le_bytes());
        data.push(0); // track_volume = false

        // Coin-creator pools are supported (their creator/pool-v2/buyback fee
        // accounts are passed above). Cashback-coin pools use a different
        // remaining-account layout this program does not build, so they stay
        // fail-closed.
        let (is_cashback_coin, _has_coin_creator) = pool_flags(&accounts.pool)?;
        require!(!is_cashback_coin, TreasuryError::UnsupportedPumpSwapPool);

        // Ordered exactly as the PumpSwap `buy` instruction expects. `user`
        // (the treasury PDA) is the only signer; writability mirrors the IDL.
        let mut metas = vec![
            AccountMeta::new(*accounts.pool.key, false),
            AccountMeta::new(*accounts.user.key, true),
            AccountMeta::new_readonly(*accounts.global_config.key, false),
            AccountMeta::new_readonly(*accounts.base_mint.key, false),
            AccountMeta::new_readonly(*accounts.quote_mint.key, false),
            AccountMeta::new(*accounts.user_base_token_account.key, false),
            AccountMeta::new(*accounts.user_quote_token_account.key, false),
            AccountMeta::new(*accounts.pool_base_token_account.key, false),
            AccountMeta::new(*accounts.pool_quote_token_account.key, false),
            AccountMeta::new_readonly(*accounts.protocol_fee_recipient.key, false),
            AccountMeta::new(*accounts.protocol_fee_recipient_token_account.key, false),
            AccountMeta::new_readonly(*accounts.base_token_program.key, false),
            AccountMeta::new_readonly(*accounts.quote_token_program.key, false),
            AccountMeta::new_readonly(*accounts.system_program.key, false),
            AccountMeta::new_readonly(*accounts.associated_token_program.key, false),
            AccountMeta::new_readonly(*accounts.event_authority.key, false),
            AccountMeta::new_readonly(*accounts.program.key, false),
            AccountMeta::new(*accounts.coin_creator_vault_ata.key, false),
            AccountMeta::new_readonly(*accounts.coin_creator_vault_authority.key, false),
            AccountMeta::new_readonly(*accounts.global_volume_accumulator.key, false),
            AccountMeta::new(*accounts.user_volume_accumulator.key, false),
            AccountMeta::new_readonly(*accounts.fee_config.key, false),
            AccountMeta::new_readonly(*accounts.fee_program.key, false),
        ];
        // Buyback remaining accounts for a coin-creator pool, in SDK order:
        // pool-v2 PDA (readonly), buyback fee recipient (readonly), its token
        // account (writable).
        metas.push(AccountMeta::new_readonly(*accounts.pool_v2.key, false));
        metas.push(AccountMeta::new_readonly(
            *accounts.buyback_fee_recipient.key,
            false,
        ));
        metas.push(AccountMeta::new(
            *accounts.buyback_fee_recipient_token_account.key,
            false,
        ));

        let ix = Instruction {
            program_id: *accounts.program.key,
            accounts: metas,
            data,
        };

        let mut infos = vec![
            accounts.pool,
            accounts.user,
            accounts.global_config,
            accounts.base_mint,
            accounts.quote_mint,
            accounts.user_base_token_account,
            accounts.user_quote_token_account,
            accounts.pool_base_token_account,
            accounts.pool_quote_token_account,
            accounts.protocol_fee_recipient,
            accounts.protocol_fee_recipient_token_account,
            accounts.base_token_program,
            accounts.quote_token_program,
            accounts.system_program,
            accounts.associated_token_program,
            accounts.event_authority,
            accounts.program,
            accounts.coin_creator_vault_ata,
            accounts.coin_creator_vault_authority,
            accounts.global_volume_accumulator,
            accounts.user_volume_accumulator,
            accounts.fee_config,
            accounts.fee_program,
        ];
        infos.push(accounts.pool_v2);
        infos.push(accounts.buyback_fee_recipient);
        infos.push(accounts.buyback_fee_recipient_token_account);

        invoke_signed(&ix, &infos, signer_seeds)?;
        Ok(())
    }

    fn pool_flags(pool: &AccountInfo) -> Result<(bool, bool)> {
        let data = pool.try_borrow_data()?;
        let coin_creator_bytes = data
            .get(POOL_COIN_CREATOR_OFFSET..POOL_COIN_CREATOR_OFFSET + 32)
            .ok_or(TreasuryError::InvalidPool)?;
        let mut coin_creator = [0u8; 32];
        coin_creator.copy_from_slice(coin_creator_bytes);
        let has_coin_creator = Pubkey::new_from_array(coin_creator) != Pubkey::default();
        let is_cashback_coin = data
            .get(POOL_IS_CASHBACK_OFFSET)
            .copied()
            .ok_or(TreasuryError::InvalidPool)?
            != 0;
        Ok((is_cashback_coin, has_coin_creator))
    }
}

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,

    #[account(
        init,
        payer = authority,
        space = 8 + Treasury::INIT_SPACE,
        seeds = [TREASURY_SEED],
        bump
    )]
    pub treasury: Account<'info, Treasury>,

    // USDC is classic SPL Token; $CASHBACK is a pump.fun Token-2022 mint, so
    // its side goes through the token interface and carries its own program.
    pub usdc_mint: Account<'info, Mint>,
    pub cashback_mint: InterfaceAccount<'info, MintInterface>,

    #[account(
        init,
        payer = authority,
        associated_token::mint = usdc_mint,
        associated_token::authority = treasury,
        associated_token::token_program = token_program
    )]
    pub usdc_vault: Account<'info, TokenAccount>,

    #[account(
        init,
        payer = authority,
        associated_token::mint = cashback_mint,
        associated_token::authority = treasury,
        associated_token::token_program = cashback_token_program
    )]
    pub cashback_vault: InterfaceAccount<'info, TokenAccountInterface>,

    pub token_program: Program<'info, Token>,
    pub cashback_token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct BurnCashback<'info> {
    pub authority: Signer<'info>,

    #[account(
        mut,
        seeds = [TREASURY_SEED],
        bump = treasury.bump,
        has_one = authority @ TreasuryError::Unauthorized
    )]
    pub treasury: Account<'info, Treasury>,

    #[account(mut, address = treasury.cashback_vault @ TreasuryError::WrongVault)]
    pub cashback_vault: InterfaceAccount<'info, TokenAccountInterface>,

    #[account(mut, address = treasury.cashback_mint @ TreasuryError::WrongVault)]
    pub cashback_mint: InterfaceAccount<'info, MintInterface>,

    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct UpdateConfig<'info> {
    pub authority: Signer<'info>,

    #[account(
        mut,
        seeds = [TREASURY_SEED],
        bump = treasury.bump,
        has_one = authority @ TreasuryError::Unauthorized
    )]
    pub treasury: Account<'info, Treasury>,
}

#[derive(Accounts)]
pub struct ConfigureOracle<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,

    #[account(
        seeds = [TREASURY_SEED],
        bump = treasury.bump,
        has_one = authority @ TreasuryError::Unauthorized
    )]
    pub treasury: Account<'info, Treasury>,

    #[account(
        init_if_needed,
        payer = authority,
        space = 8 + OracleConfig::INIT_SPACE,
        seeds = [ORACLE_CONFIG_SEED],
        bump
    )]
    pub oracle_config: Account<'info, OracleConfig>,

    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct CrankBuyback<'info> {
    /// Anyone. Pays rent for the BuybackRecord; everything else is enforced by
    /// the oracle quote, the pinned config, and the price floor.
    #[account(mut)]
    pub cranker: Signer<'info>,

    #[account(
        mut,
        seeds = [TREASURY_SEED],
        bump = treasury.bump
    )]
    pub treasury: Box<Account<'info, Treasury>>,

    #[account(
        mut,
        seeds = [ORACLE_CONFIG_SEED],
        bump = oracle_config.bump
    )]
    pub oracle_config: Box<Account<'info, OracleConfig>>,

    /// CHECK: the Switchboard queue the quote must come from; pinned to the
    /// oracle config and handed to the QuoteVerifier.
    #[account(address = oracle_config.switchboard_queue @ TreasuryError::InvalidOracleQueue)]
    pub queue: AccountInfo<'info>,

    pub slothashes: Sysvar<'info, SlotHashes>,
    pub instructions: Sysvar<'info, Instructions>,

    #[account(
        mut,
        address = treasury.usdc_vault @ TreasuryError::WrongVault
    )]
    pub usdc_vault: Box<Account<'info, TokenAccount>>,

    #[account(
        mut,
        address = treasury.cashback_vault @ TreasuryError::WrongVault
    )]
    pub cashback_vault: Box<InterfaceAccount<'info, TokenAccountInterface>>,

    #[account(
        init,
        payer = cranker,
        space = 8 + BuybackRecord::INIT_SPACE,
        seeds = [BUYBACK_SEED, treasury.buyback_count.to_le_bytes().as_ref()],
        bump
    )]
    pub buyback: Box<Account<'info, BuybackRecord>>,

    #[account(mut, address = treasury.cashback_mint @ TreasuryError::WrongVault)]
    pub base_mint: Box<InterfaceAccount<'info, MintInterface>>,
    /// CHECK: pinned to treasury.usdc_mint; forwarded into the PumpSwap CPI.
    #[account(address = treasury.usdc_mint @ TreasuryError::WrongVault)]
    pub quote_mint: UncheckedAccount<'info>,

    // ---- PumpSwap pool accounts ----
    // Unlike the authority path, the pool is PINNED to the oracle config: the
    // price floor is computed from these reserves, so the cranker must not be
    // able to point the crank at a pool they control.
    /// CHECK: pinned canonical PumpSwap pool; also validated by PumpSwap in the CPI.
    #[account(mut, address = oracle_config.pool @ TreasuryError::InvalidPool)]
    pub pool: UncheckedAccount<'info>,
    /// CHECK: PumpSwap global config; validated by the PumpSwap program.
    pub global_config: UncheckedAccount<'info>,
    // Typed token accounts so the price floor can read live reserves. PumpSwap
    // validates in the CPI that these are the pinned pool's actual vaults.
    #[account(mut)]
    pub pool_base_token_account: Box<InterfaceAccount<'info, TokenAccountInterface>>,
    #[account(mut)]
    pub pool_quote_token_account: Box<Account<'info, TokenAccount>>,
    /// CHECK: protocol fee recipient; validated by the PumpSwap program.
    pub protocol_fee_recipient: UncheckedAccount<'info>,
    /// CHECK: protocol fee recipient token account; validated by the PumpSwap program.
    #[account(mut)]
    pub protocol_fee_recipient_token_account: UncheckedAccount<'info>,
    // $CASHBACK is Token-2022; validated as a real token program (Tokenkeg or
    // Token-2022) and used for both the PumpSwap CPI and the burn.
    pub base_token_program: Interface<'info, TokenInterface>,
    /// CHECK: quote token program (Tokenkeg/Token-2022); validated by the PumpSwap program.
    pub quote_token_program: UncheckedAccount<'info>,
    /// CHECK: associated token program; validated by the PumpSwap program.
    pub associated_token_program: UncheckedAccount<'info>,
    /// CHECK: PumpSwap event authority PDA; validated by the PumpSwap program.
    pub event_authority: UncheckedAccount<'info>,
    /// CHECK: coin creator fee vault ATA; validated by the PumpSwap program.
    #[account(mut)]
    pub coin_creator_vault_ata: UncheckedAccount<'info>,
    /// CHECK: coin creator fee vault authority PDA; validated by the PumpSwap program.
    pub coin_creator_vault_authority: UncheckedAccount<'info>,
    /// CHECK: PumpSwap cashback volume PDA; validated by the PumpSwap program.
    pub global_volume_accumulator: UncheckedAccount<'info>,
    /// CHECK: PumpSwap user volume PDA for the treasury PDA; validated by PumpSwap.
    #[account(mut)]
    pub user_volume_accumulator: UncheckedAccount<'info>,
    /// CHECK: PumpSwap fee config PDA; validated by the PumpSwap fee program.
    pub fee_config: UncheckedAccount<'info>,
    /// CHECK: pinned PumpSwap fee program required by the current PumpSwap IDL.
    #[account(address = PUMPSWAP_FEE_PROGRAM_ID @ TreasuryError::InvalidFeeProgram)]
    pub fee_program: UncheckedAccount<'info>,
    /// CHECK: PumpSwap pool-v2 PDA (["pool-v2", base_mint]); required as the
    /// first buyback remaining account for coin-creator pools; validated by the
    /// PumpSwap program.
    pub pool_v2: UncheckedAccount<'info>,
    /// CHECK: PumpSwap buyback fee recipient; validated by the PumpSwap program.
    pub buyback_fee_recipient: UncheckedAccount<'info>,
    /// CHECK: PumpSwap buyback fee recipient quote-token ATA.
    #[account(mut)]
    pub buyback_fee_recipient_token_account: UncheckedAccount<'info>,

    /// CHECK: pinned against `treasury.swap_program` before the CPI (PumpSwap program id).
    pub swap_program: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
}

/// Global program config + cumulative, publicly readable counters.
#[account]
#[derive(InitSpace)]
pub struct Treasury {
    pub authority: Pubkey,
    pub usdc_mint: Pubkey,
    pub cashback_mint: Pubkey,
    pub usdc_vault: Pubkey,
    pub cashback_vault: Pubkey,
    /// Pinned AMM program the buyback is allowed to CPI into (pump.fun/PumpSwap).
    pub swap_program: Pubkey,
    /// Share of attested revenue routed to buy-and-burn, in bps (500 = 5%).
    pub buyback_bps: u16,
    pub buyback_count: u64,
    /// Cumulative USDC actually swapped, in base units. The crank's lifetime
    /// invariant: this may never exceed `attested_cents * buyback_bps`.
    pub total_spent_base_units: u128,
    /// Cumulative $CASHBACK bought back, in token base units.
    pub total_cashback_bought: u128,
    /// Cumulative $CASHBACK burned (buy-and-burn + manual burns), in base units.
    pub total_cashback_burned: u128,
    pub bump: u8,
}

/// One executed buyback swap, written by the permissionless oracle crank. The
/// transparency page joins these against the campaign list (FIFO by campaign
/// completion time) for per-campaign attribution.
#[account]
#[derive(InitSpace)]
pub struct BuybackRecord {
    pub index: u64,
    pub usdc_in: u64,
    pub cashback_out: u64,
    pub cashback_burned: u64,
    /// Switchboard-attested cumulative completed-campaign revenue (USD cents)
    /// that authorized this crank.
    pub attested_total_cents: u64,
    /// Who submitted the transaction (any funded keypair).
    pub cranked_by: Pubkey,
    pub executed_at: i64,
    pub executed_slot: u64,
    pub bump: u8,
}

/// Everything the permissionless crank trusts, pinned by the authority once.
#[account]
#[derive(InitSpace)]
pub struct OracleConfig {
    /// Switchboard queue (oracle subnet) quotes must be signed by.
    pub switchboard_queue: Pubkey,
    /// Feed id (hash of the stored job definition: the /v1/oracle/revenue URL +
    /// `$.total_completed_settled_cents` JSON path).
    pub revenue_feed_id: [u8; 32],
    /// Canonical PumpSwap $CASHBACK/USDC pool the price floor reads reserves from.
    pub pool: Pubkey,
    /// Reject quotes older than this many slots.
    pub max_quote_age_slots: u64,
    /// Price floor tolerance vs. the reserve-implied output, in bps.
    pub max_slippage_bps: u16,
    /// Per-crank USDC spend ceiling, in base units.
    pub max_tranche_base_units: u64,
    /// Minimum slots between cranks.
    pub crank_cooldown_slots: u64,
    /// Slot of the last successful crank (0 = never cranked).
    pub last_crank_slot: u64,
    /// Last attested cumulative revenue figure, for dashboards/debugging.
    pub last_attested_total_cents: u64,
    pub bump: u8,
}

#[event]
pub struct TreasuryInitialized {
    pub authority: Pubkey,
    pub usdc_mint: Pubkey,
    pub cashback_mint: Pubkey,
    pub swap_program: Pubkey,
    pub buyback_bps: u16,
}

#[event]
pub struct CashbackBurned {
    pub amount: u64,
    pub total_burned: u128,
}

#[event]
pub struct ConfigUpdated {
    pub authority: Pubkey,
    pub buyback_bps: u16,
    pub swap_program: Pubkey,
}

#[event]
pub struct OracleConfigured {
    pub switchboard_queue: Pubkey,
    pub revenue_feed_id: [u8; 32],
    pub pool: Pubkey,
    pub max_quote_age_slots: u64,
    pub max_slippage_bps: u16,
    pub max_tranche_base_units: u64,
    pub crank_cooldown_slots: u64,
}

#[event]
pub struct BuybackCranked {
    pub index: u64,
    pub usdc_in: u64,
    pub cashback_out: u64,
    pub cashback_burned: u64,
    pub attested_total_cents: u64,
    pub cranked_by: Pubkey,
    pub executed_slot: u64,
}

#[error_code]
pub enum TreasuryError {
    #[msg("Only the treasury authority may perform this action")]
    Unauthorized,
    #[msg("buyback_bps must be between 0 and 10000")]
    InvalidBps,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("Requested buyback exceeds the accrued, unspent budget")]
    BudgetExceeded,
    #[msg("USDC vault balance is lower than the requested buyback amount")]
    InsufficientVaultBalance,
    #[msg("CPI target does not match the configured swap program")]
    UnauthorizedSwapProgram,
    #[msg("A passed vault does not match the treasury configuration")]
    WrongVault,
    #[msg("Swap returned less $CASHBACK than the slippage minimum")]
    SlippageExceeded,
    #[msg("Swap spent more USDC than authorized")]
    SpentTooMuch,
    #[msg("USDC vault balance increased during a buyback")]
    VaultBalanceIncreased,
    #[msg("Swap delivered no $CASHBACK to the vault")]
    NothingReceived,
    #[msg("Arithmetic overflow")]
    MathOverflow,
    #[msg("Oracle config is missing or has no feed id pinned")]
    OracleNotConfigured,
    #[msg("Queue account does not match the pinned Switchboard queue")]
    InvalidOracleQueue,
    #[msg("Switchboard quote failed verification (signature, queue, or staleness)")]
    InvalidOracleQuote,
    #[msg("Quote does not contain the pinned revenue feed")]
    OracleFeedMismatch,
    #[msg("Attested value is not a non-negative integer cent count")]
    InvalidOracleValue,
    #[msg("Crank cooldown has not elapsed")]
    CrankCooldownActive,
    #[msg("Requested spend exceeds the per-crank tranche cap")]
    TrancheExceeded,
    #[msg("base_amount_out is below the reserve-implied price floor")]
    PriceFloorNotMet,
    #[msg("Pool does not match the pinned canonical pool")]
    InvalidPool,
    #[msg("Fee program does not match the PumpSwap fee program")]
    InvalidFeeProgram,
    #[msg("Pinned PumpSwap pool requires unsupported optional remaining accounts")]
    UnsupportedPumpSwapPool,
}
