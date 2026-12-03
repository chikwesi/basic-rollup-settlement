use anchor_lang::prelude::*;

use crate::{
    constants::{COMMITMENT_SEED, CONFIG_SEED},
    error::SettlementError,
    state::{Commitment, Config, Treasury},
};

#[derive(Accounts)]
pub struct Commit<'info> {
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    /// CHECK: Ownership, zero data and signer status are checked in the handler.
    #[account(mut, signer)]
    pub wallet: UncheckedAccount<'info>,
    #[account(mut, address = config.treasury @ SettlementError::InvalidTreasury)]
    pub treasury: Account<'info, Treasury>,
    #[account(init, payer = fee_payer, space = 8 + Commitment::INIT_SPACE, seeds = [COMMITMENT_SEED, wallet.key().as_ref()], bump)]
    pub commitment: Account<'info, Commitment>,
    #[account(mut)]
    pub fee_payer: Signer<'info>,
    pub system_program: Program<'info, System>,
}

pub fn handle_commit(ctx: Context<Commit>) -> Result<()> {
    require_keys_eq!(
        *ctx.accounts.wallet.owner,
        crate::ID,
        SettlementError::WalletNotCommitted
    );
    require!(
        ctx.accounts.wallet.data_len() == 0,
        SettlementError::WalletHasData
    );

    let reserve = Rent::get()?.minimum_balance(0);
    let amount = ctx
        .accounts
        .wallet
        .lamports()
        .checked_sub(reserve)
        .ok_or(SettlementError::InsufficientCommitBalance)?;

    ctx.accounts.wallet.sub_lamports(amount)?;
    ctx.accounts.treasury.add_lamports(amount)?;
    ctx.accounts.commitment.wallet = ctx.accounts.wallet.key();
    ctx.accounts.commitment.amount = amount;
    ctx.accounts.commitment.active = true;
    Ok(())
}
