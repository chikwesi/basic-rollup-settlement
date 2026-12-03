use anchor_lang::prelude::*;

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub sequencer: Pubkey,
    pub treasury: Pubkey,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct Commitment {
    pub wallet: Pubkey,
    pub amount: u64,
    pub active: bool,
}

#[account]
#[derive(InitSpace)]
pub struct Treasury {
    pub bump: u8,
}
