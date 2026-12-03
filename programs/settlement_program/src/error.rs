use anchor_lang::prelude::*;

#[error_code]
pub enum SettlementError {
    #[msg("the account is not the configured treasury")]
    InvalidTreasury,
    #[msg("the wallet is not owned by the settlement program")]
    WalletNotCommitted,
    #[msg("wallet accounts must have zero data")]
    WalletHasData,
    #[msg("wallet does not have enough lamports for its rent reserve")]
    InsufficientCommitBalance,
    #[msg("the sequencer is not authorized")]
    UnauthorizedSequencer,
    #[msg("the commitment does not belong to this wallet")]
    InvalidCommitment,
    #[msg("the commitment is inactive")]
    CommitmentInactive,
    #[msg("the treasury cannot fund this exit")]
    TreasuryInsufficient,
}
