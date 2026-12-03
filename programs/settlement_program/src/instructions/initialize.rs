use anchor_lang::prelude::*;

use crate::{
    constants::{CONFIG_SEED, TREASURY_SEED},
    state::{Config, Treasury},
};

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(init, payer = payer, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(init, payer = payer, space = 8 + Treasury::INIT_SPACE, seeds = [TREASURY_SEED], bump)]
    pub treasury: Account<'info, Treasury>,
    #[account(mut)]
    pub payer: Signer<'info>,
    pub system_program: Program<'info, System>,
}

pub fn handle_initialize(ctx: Context<Initialize>, sequencer: Pubkey) -> Result<()> {
    ctx.accounts.config.sequencer = sequencer;
    ctx.accounts.config.treasury = ctx.accounts.treasury.key();
    ctx.accounts.config.bump = ctx.bumps.config;
    ctx.accounts.treasury.bump = ctx.bumps.treasury;
    Ok(())
}
