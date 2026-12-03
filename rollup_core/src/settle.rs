use std::{env, str::FromStr};

use anchor_lang::InstructionData;
use anyhow::{Context, Result};
use serde::Serialize;
use solana_commitment_config::CommitmentConfig;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::{read_keypair_file, Keypair};
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::Transaction;

/// Local execution is not an L1 settlement proof. Settlement is trusted when configured.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SettlementStatus {
    NotConfigured,
    Configured,
}

pub(crate) struct SettlementClient {
    pub program_id: Pubkey,
    rpc: RpcClient,
    sequencer: Keypair,
    fee_payer: Keypair,
}

impl SettlementClient {
    pub fn from_env(cluster_url: &str) -> Result<Option<Self>> {
        let Some(program_id) = env::var_os("ROLLUP_SETTLEMENT_PROGRAM_ID") else {
            return Ok(None);
        };
        let sequencer_path = env::var("ROLLUP_SETTLEMENT_SEQUENCER_KEYPAIR")
            .context("ROLLUP_SETTLEMENT_SEQUENCER_KEYPAIR is required")?;
        let fee_payer_path = env::var("ROLLUP_SETTLEMENT_FEE_PAYER_KEYPAIR")
            .context("ROLLUP_SETTLEMENT_FEE_PAYER_KEYPAIR is required")?;
        Ok(Some(Self {
            program_id: Pubkey::from_str(&program_id.to_string_lossy())
                .context("invalid ROLLUP_SETTLEMENT_PROGRAM_ID")?,
            rpc: RpcClient::new_with_commitment(
                cluster_url.to_owned(),
                CommitmentConfig::confirmed(),
            ),
            sequencer: read_keypair_file(sequencer_path)
                .map_err(|error| anyhow::anyhow!("reading settlement sequencer: {error}"))?,
            fee_payer: read_keypair_file(fee_payer_path)
                .map_err(|error| anyhow::anyhow!("reading settlement fee payer: {error}"))?,
        }))
    }

    pub fn exit(&self, wallet: Pubkey, final_balance: u64) -> Result<Signature> {
        let (config, _) = Pubkey::find_program_address(&[b"config"], &self.program_id);
        let (treasury, _) = Pubkey::find_program_address(&[b"treasury"], &self.program_id);
        let (commitment, _) =
            Pubkey::find_program_address(&[b"commitment", wallet.as_ref()], &self.program_id);
        let ix = Instruction {
            program_id: self.program_id,
            accounts: vec![
                AccountMeta::new_readonly(config, false),
                AccountMeta::new_readonly(self.sequencer.pubkey(), true),
                AccountMeta::new(wallet, false),
                AccountMeta::new(treasury, false),
                AccountMeta::new(commitment, false),
                AccountMeta::new(self.fee_payer.pubkey(), true),
            ],
            data: settlement_program::instruction::Exit { final_balance }.data(),
        };
        let blockhash = self.rpc.get_latest_blockhash()?;
        let transaction = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.fee_payer.pubkey()),
            &[&self.sequencer, &self.fee_payer],
            blockhash,
        );
        self.rpc
            .send_and_confirm_transaction(&transaction)
            .context("settling wallet exit")
    }

    pub fn commitment_amount(&self, wallet: Pubkey) -> Result<u64> {
        let (commitment, _) =
            Pubkey::find_program_address(&[b"commitment", wallet.as_ref()], &self.program_id);
        let account = self.rpc.get_account(&commitment)?;
        anyhow::ensure!(account.data.len() >= 49, "invalid commitment account data");
        anyhow::ensure!(account.data[48] == 1, "wallet commitment is inactive");
        let bytes: [u8; 8] = account.data[40..48]
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid commitment amount"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    pub fn status(&self) -> SettlementStatus {
        SettlementStatus::Configured
    }
}
