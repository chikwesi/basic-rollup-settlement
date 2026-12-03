use std::{env, str::FromStr, time::Duration};

use anchor_lang::InstructionData;
use anyhow::{anyhow, bail, Context, Result};
use base64::{prelude::BASE64_STANDARD, Engine};
use reqwest::{Client, Response};
use serde::Serialize;
use serde_json::{json, Value};
use solana_commitment_config::CommitmentConfig;
use solana_hash::Hash;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair as keypair;
use solana_message::{
    v1::{Message, TransactionConfig},
    VersionedMessage,
};
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_signer::Signer;
use solana_system_interface::instruction as system_instruction;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction::Transaction;

const CONFIG_SEED: &[u8] = b"config";
const TREASURY_SEED: &[u8] = b"treasury";
const COMMITMENT_SEED: &[u8] = b"commitment";

/// A v1 transaction states its own limits; anything left unset is zero, not a default.
/// The System program charges 150 compute units for a transfer, and one 32 KiB page
/// covers the three accounts it loads (64 bytes each plus their data).
const TRANSFER_CONFIG: TransactionConfig = TransactionConfig::empty()
    .with_compute_unit_limit(150)
    .with_loaded_accounts_data_size_limit(32 * 1024);

#[derive(Serialize)]
struct RollupTransaction {
    sender: String,
    /// Base64 of the serialized transaction, the form Solana's `sendTransaction` takes.
    sol_transaction: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let arguments: Vec<String> = env::args().skip(1).collect();
    if let Some(command) = arguments.first().map(String::as_str) {
        match command {
            "initialize-settlement" => return initialize_settlement(&arguments[1..]),
            "commit-settlement" => return commit_settlement(&arguments[1..]),
            "exit-settlement" => return exit_settlement(&arguments[1..]),
            _ => {}
        }
    }
    if !(3..=4).contains(&arguments.len()) {
        bail!("Usage: rollup_client <keypair.json> <recipient-pubkey> <lamports> [rollup-url]");
    }
    let recipient: Pubkey = arguments[1]
        .parse()
        .context("invalid recipient public key")?;
    let lamports: u64 = arguments[2]
        .parse()
        .context("lamports must be a positive integer")?;
    if lamports == 0 {
        bail!("lamports must be greater than zero");
    }
    let payer = keypair::read_keypair_file(&arguments[0])
        .map_err(|error| anyhow!("failed to read keypair {}: {error}", arguments[0]))?;
    let rollup_url = arguments
        .get(3)
        .map(String::as_str)
        .unwrap_or("http://127.0.0.1:8080")
        .trim_end_matches('/');
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("create HTTP client")?;

    let response = client
        .get(format!("{rollup_url}/get_latest_blockhash"))
        .send()
        .await
        .context("request rollup blockhash")?;
    let latest_blockhash = read_response(response).await?;
    let blockhash: Hash = latest_blockhash["blockhash"]
        .as_str()
        .context("rollup response is missing blockhash")?
        .parse()
        .context("rollup returned an invalid blockhash")?;

    // Build and sign a v1 transaction, the current Mainnet format (up to 4096 bytes).
    let instruction = system_instruction::transfer(&payer.pubkey(), &recipient, lamports);
    let message = Message::try_compile_with_config(
        &payer.pubkey(),
        &[instruction],
        blockhash,
        TRANSFER_CONFIG,
    )
    .context("compile transfer message")?;
    let transaction = VersionedTransaction::try_new(VersionedMessage::V1(message), &[&payer])
        .context("sign transfer")?;
    let wire_transaction = wincode::serialize(&transaction).context("serialize transfer")?;

    let request = RollupTransaction {
        sender: payer.pubkey().to_string(),
        sol_transaction: BASE64_STANDARD.encode(wire_transaction),
    };
    let response = client
        .post(format!("{rollup_url}/submit_transaction"))
        .json(&request)
        .send()
        .await
        .context("submit transfer to rollup")?;
    let receipt = read_response(response).await?;
    if receipt["status"].as_str() != Some("executed") {
        bail!("rollup did not execute the transfer: {receipt}");
    }

    let signature = receipt["signature"]
        .as_str()
        .context("rollup receipt is missing transaction signature")?;
    let response = client
        .post(format!("{rollup_url}/get_transaction"))
        .json(&json!({ "get_tx": signature }))
        .send()
        .await
        .context("retrieve transfer receipt")?;
    let transaction_record = read_response(response).await?;
    println!("{}", serde_json::to_string_pretty(&transaction_record)?);
    Ok(())
}

fn initialize_settlement(arguments: &[String]) -> Result<()> {
    if arguments.len() != 4 {
        bail!("Usage: rollup_client initialize-settlement <fee-payer.json> <sequencer-pubkey> <program-id> <rpc-url>");
    }
    let fee_payer = keypair::read_keypair_file(&arguments[0])
        .map_err(|error| anyhow!("failed to read fee payer {}: {error}", arguments[0]))?;
    let sequencer = Pubkey::from_str(&arguments[1]).context("invalid sequencer public key")?;
    let program_id = Pubkey::from_str(&arguments[2]).context("invalid settlement program id")?;
    let rpc = RpcClient::new_with_commitment(arguments[3].clone(), CommitmentConfig::confirmed());
    let (config, _) = Pubkey::find_program_address(&[CONFIG_SEED], &program_id);
    let (treasury, _) = Pubkey::find_program_address(&[TREASURY_SEED], &program_id);
    let ix = Instruction {
        program_id,
        accounts: vec![
            AccountMeta::new(config, false),
            AccountMeta::new(treasury, false),
            AccountMeta::new(fee_payer.pubkey(), true),
            AccountMeta::new_readonly(solana_system_interface::program::ID, false),
        ],
        data: settlement_program::instruction::Initialize { sequencer }.data(),
    };
    let blockhash = rpc.get_latest_blockhash()?;
    let tx = Transaction::new_signed_with_payer(
        &[ix],
        Some(&fee_payer.pubkey()),
        &[&fee_payer],
        blockhash,
    );
    println!("{}", rpc.send_and_confirm_transaction(&tx)?);
    Ok(())
}

fn commit_settlement(arguments: &[String]) -> Result<()> {
    if arguments.len() != 4 {
        bail!("Usage: rollup_client commit-settlement <wallet.json> <fee-payer.json> <program-id> <rpc-url>");
    }
    let wallet = keypair::read_keypair_file(&arguments[0])
        .map_err(|error| anyhow!("failed to read wallet {}: {error}", arguments[0]))?;
    let fee_payer = keypair::read_keypair_file(&arguments[1])
        .map_err(|error| anyhow!("failed to read fee payer {}: {error}", arguments[1]))?;
    let program_id = Pubkey::from_str(&arguments[2]).context("invalid settlement program id")?;
    let rpc = RpcClient::new_with_commitment(arguments[3].clone(), CommitmentConfig::confirmed());
    let (config, _) = Pubkey::find_program_address(&[CONFIG_SEED], &program_id);
    let (treasury, _) = Pubkey::find_program_address(&[TREASURY_SEED], &program_id);
    let (commitment, _) =
        Pubkey::find_program_address(&[COMMITMENT_SEED, wallet.pubkey().as_ref()], &program_id);
    let assign = solana_system_interface::instruction::assign(&wallet.pubkey(), &program_id);
    let commit = Instruction {
        program_id,
        accounts: vec![
            AccountMeta::new_readonly(config, false),
            AccountMeta::new(wallet.pubkey(), true),
            AccountMeta::new(treasury, false),
            AccountMeta::new(commitment, false),
            AccountMeta::new(fee_payer.pubkey(), true),
            AccountMeta::new_readonly(solana_system_interface::program::ID, false),
        ],
        data: settlement_program::instruction::Commit {}.data(),
    };
    let blockhash = rpc.get_latest_blockhash()?;
    let tx = Transaction::new_signed_with_payer(
        &[assign, commit],
        Some(&fee_payer.pubkey()),
        &[&wallet, &fee_payer],
        blockhash,
    );
    println!("{}", rpc.send_and_confirm_transaction(&tx)?);
    Ok(())
}

fn exit_settlement(arguments: &[String]) -> Result<()> {
    if arguments.len() != 6 {
        bail!("Usage: rollup_client exit-settlement <wallet-pubkey> <sequencer.json> <fee-payer.json> <program-id> <rpc-url> <final-lamports>");
    }
    let wallet = Pubkey::from_str(&arguments[0]).context("invalid wallet public key")?;
    let sequencer = keypair::read_keypair_file(&arguments[1])
        .map_err(|error| anyhow!("failed to read sequencer {}: {error}", arguments[1]))?;
    let fee_payer = keypair::read_keypair_file(&arguments[2])
        .map_err(|error| anyhow!("failed to read fee payer {}: {error}", arguments[2]))?;
    let program_id = Pubkey::from_str(&arguments[3]).context("invalid settlement program id")?;
    let final_balance: u64 = arguments[5].parse().context("invalid final lamports")?;
    let rpc = RpcClient::new_with_commitment(arguments[4].clone(), CommitmentConfig::confirmed());
    let (config, _) = Pubkey::find_program_address(&[CONFIG_SEED], &program_id);
    let (treasury, _) = Pubkey::find_program_address(&[TREASURY_SEED], &program_id);
    let (commitment, _) =
        Pubkey::find_program_address(&[COMMITMENT_SEED, wallet.as_ref()], &program_id);
    let ix = Instruction {
        program_id,
        accounts: vec![
            AccountMeta::new_readonly(config, false),
            AccountMeta::new_readonly(sequencer.pubkey(), true),
            AccountMeta::new(wallet, false),
            AccountMeta::new(treasury, false),
            AccountMeta::new(commitment, false),
            AccountMeta::new(fee_payer.pubkey(), true),
        ],
        data: settlement_program::instruction::Exit { final_balance }.data(),
    };
    let blockhash = rpc.get_latest_blockhash()?;
    let tx = Transaction::new_signed_with_payer(
        &[ix],
        Some(&fee_payer.pubkey()),
        &[&sequencer, &fee_payer],
        blockhash,
    );
    println!("{}", rpc.send_and_confirm_transaction(&tx)?);
    Ok(())
}

async fn read_response(response: Response) -> Result<Value> {
    let status = response.status();
    let body = response.text().await.context("read rollup response")?;
    if !status.is_success() {
        bail!("rollup returned HTTP {status}: {body}");
    }
    serde_json::from_str(&body).context("rollup returned invalid JSON")
}
