pub mod constants;
pub mod error;
pub mod instructions;
pub mod state;

use anchor_lang::prelude::*;

pub use constants::*;
pub use instructions::*;
pub use state::*;

declare_id!("Ee9nmQjTQUwu3axsYDmLG7HwxMmevTMxKsMx2bRbdnss");

#[program]
pub mod settlement_program {
    use super::*;

    pub fn initialize(ctx: Context<Initialize>, sequencer: Pubkey) -> Result<()> {
        crate::instructions::initialize::handle_initialize(ctx, sequencer)
    }

    pub fn commit(ctx: Context<Commit>) -> Result<()> {
        crate::instructions::commit::handle_commit(ctx)
    }

    pub fn exit(ctx: Context<Exit>, final_balance: u64) -> Result<()> {
        crate::instructions::exit::handle_exit(ctx, final_balance)
    }
}
