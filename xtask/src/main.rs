//! Project tasks, run as `cargo xtask <task>`.

use std::{
    env, fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use reqwest::{blocking::Client, StatusCode};
use serde_json::{json, Value};
use solana_commitment_config::CommitmentConfig;
use solana_keypair::{read_keypair_file, write_keypair_file, Keypair};
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_signature::Signature;
use solana_signer::Signer;

const USAGE: &str = "\
Usage: cargo xtask <task>

Tasks:
  demo       Create the demo keys and genesis in demo/ and print how to run the rollup
  verify     Format, lint and test the workspace, then run the smoke test
  smoke      Run the real server and client on loopback and check the resulting balances
  settlement Prove commit, transfer, exit, refusals and fees on a local validator
  mainnet    Compare the rollup's Mainnet snapshot with the live cluster (needs network)
  live       Pull an account from ROLLUP_TEST_CLUSTER_URL (default devnet; needs network)";

const GENESIS_LAMPORTS: u64 = 10_000_000_000;
const TRANSFER_LAMPORTS: u64 = 100_000_000;
const TRANSFERS: u64 = 2;
const FEE_LAMPORTS: u64 = 5_000;

const AUTHORITY_LAMPORTS: u64 = 50_000_000_000;
const WALLET_LAMPORTS: u64 = 2_000_000_000;
const SETTLEMENT_TRANSFER_LAMPORTS: u64 = 100_000_000;
const ROLLUP_FEE_LAMPORTS: u64 = 5_000;
const CLUSTER_FEE_PER_SIGNATURE: u64 = 5_000;
/// The authority balance is sampled after `initialize`, so these are the signatures in
/// the two commits and two exits: each carries the wallet or sequencer plus the payer.
const CLUSTER_SIGNATURES_AFTER_INIT: u64 = 8;

fn main() -> Result<()> {
    match env::args().nth(1).as_deref() {
        Some("demo") => demo(),
        Some("verify") => verify(),
        Some("smoke") => smoke(),
        Some("settlement") => settlement(),
        Some("mainnet") => ignored_test("mainnet_snapshot_is_current"),
        Some("live") => ignored_test("live_cluster_account_matches_the_rollup"),
        _ => bail!("{USAGE}"),
    }
}

fn verify() -> Result<()> {
    cargo(&["fmt", "--all"])?;
    cargo(&[
        "clippy",
        "--workspace",
        "--all-targets",
        "--locked",
        "--",
        "-D",
        "warnings",
    ])?;
    cargo(&["test", "--workspace", "--locked"])?;

    smoke()
}

/// Creates the demo keys and genesis, then prints how to run the rollup by hand.
fn demo() -> Result<()> {
    let (payer, _) = demo_keypair("payer")?;
    let recipient = demo_keypair("recipient")?.0.pubkey();
    demo_genesis(&payer)?;

    println!(
        "The demo keys and genesis are in demo/, which git ignores.\n\n\
         Start the rollup:\n  \
         ROLLUP_GENESIS=demo/genesis.json cargo run -p rollup_core --locked\n\n\
         In a second terminal, pay the recipient and read its balance:\n  \
         cargo run -p rollup_client --locked -- demo/payer.json {recipient} {TRANSFER_LAMPORTS}\n  \
         curl http://127.0.0.1:8080/get_account/{recipient}"
    );
    Ok(())
}

/// The keypair in `demo/<name>.json`. It is created the first time it is asked for
/// and reused by every later run. Git ignores the folder, so the keys stay local.
fn demo_keypair(name: &str) -> Result<(Keypair, PathBuf)> {
    let directory = workspace_root().join("demo");
    fs::create_dir_all(&directory)?;
    let file = directory.join(format!("{name}.json"));

    let keypair = if file.exists() {
        read_keypair_file(&file)
            .map_err(|error| anyhow::anyhow!("reading {}: {error}", file.display()))?
    } else {
        let keypair = Keypair::new();
        write_keypair_file(&keypair, &file)
            .map_err(|error| anyhow::anyhow!("writing {}: {error}", file.display()))?;
        keypair
    };
    Ok((keypair, file))
}

/// Writes `demo/genesis.json`, which funds the demo payer.
fn demo_genesis(payer: &Keypair) -> Result<PathBuf> {
    let file = workspace_root().join("demo").join("genesis.json");
    let genesis = json!({"accounts": [
        {"address": payer.pubkey().to_string(), "lamports": GENESIS_LAMPORTS}
    ]});
    fs::write(&file, serde_json::to_vec_pretty(&genesis)?)?;
    Ok(file)
}

/// Runs one of the tests that plain `cargo test` skips because it needs the network.
fn ignored_test(name: &str) -> Result<()> {
    cargo(&[
        "test",
        "--package",
        "rollup_core",
        "--locked",
        name,
        "--",
        "--ignored",
        "--nocapture",
    ])
}

/// Sends two identical transfers with the real client to the real server, then checks
/// the receipts, the exact balances and a clean shutdown on SIGTERM.
fn smoke() -> Result<()> {
    cargo(&["build", "--workspace", "--locked"])?;

    let binaries = target_directory().join("debug");
    let artifacts = target_directory().join("verification").join("cli");
    fs::create_dir_all(&artifacts)?;

    // Phase 1, fixtures: the demo keys, created on the first run and reused after it.
    let (payer, payer_file) = demo_keypair("payer")?;
    let recipient = demo_keypair("recipient")?.0.pubkey();
    let genesis_file = demo_genesis(&payer)?;

    // Phase 2, server: start the rollup on a free loopback port and wait until it answers.
    let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let url = format!("http://{address}");
    let log = fs::File::create(artifacts.join("server.log"))?;
    let mut server = Server(
        Command::new(binaries.join("rollup_core"))
            .env("ROLLUP_GENESIS", &genesis_file)
            .env("ROLLUP_BIND", address.to_string())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .spawn()
            .context("starting rollup_core")?,
    );
    let http = Client::builder().timeout(Duration::from_secs(5)).build()?;
    server.wait_until_ready(&http, &url)?;

    // Phase 3, transfers: the same payment twice must give two distinct transactions.
    let mut receipts = Vec::new();
    for _ in 0..TRANSFERS {
        let output = Command::new(binaries.join("rollup_client"))
            .arg(&payer_file)
            .arg(recipient.to_string())
            .arg(TRANSFER_LAMPORTS.to_string())
            .arg(&url)
            .output()
            .context("running rollup_client")?;
        ensure!(
            output.status.success(),
            "rollup_client failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let receipt: Value = serde_json::from_slice(&output.stdout)?;
        ensure!(receipt["status"] == "executed", "receipt: {receipt}");
        ensure!(receipt["version"] == 1, "client must send v1: {receipt}");
        ensure!(receipt["fee"] == FEE_LAMPORTS, "receipt: {receipt}");
        ensure!(receipt["settlement"] == "not_configured", "{receipt}");
        receipts.push(receipt);
    }
    ensure!(
        receipts[0]["signature"] != receipts[1]["signature"],
        "identical payments must still be distinct transactions"
    );

    // Phase 4, state: the balances must match the transfers and fees exactly.
    let balance = |address: String| -> Result<u64> {
        let account: Value = http
            .get(format!("{url}/get_account/{address}"))
            .send()?
            .error_for_status()?
            .json()?;
        account["lamports"].as_u64().context("lamport balance")
    };
    let payer_balance = balance(payer.pubkey().to_string())?;
    let recipient_balance = balance(recipient.to_string())?;
    let spent = TRANSFERS * (TRANSFER_LAMPORTS + FEE_LAMPORTS);
    ensure!(
        payer_balance == GENESIS_LAMPORTS - spent,
        "payer balance is {payer_balance}"
    );
    ensure!(
        recipient_balance == TRANSFERS * TRANSFER_LAMPORTS,
        "recipient balance is {recipient_balance}"
    );

    // Phase 5, shutdown: SIGTERM must end the server cleanly.
    let exit_code = server.terminate()?;
    ensure!(exit_code == 0, "SIGTERM shutdown exited with {exit_code}");

    let report = json!({
        "command": "cargo xtask smoke",
        "inputs": "The demo keypairs; demo/genesis.json; two identical v1 transfers from rollup_client",
        "payer": payer.pubkey().to_string(),
        "recipient": recipient.to_string(),
        "receipts": receipts,
        "final_balances": {"payer": payer_balance, "recipient": recipient_balance},
        "sigterm_exit_code": exit_code,
        "scope": "Real client, HTTP server and SVM on loopback; no validator, RPC network or L1 settlement",
        "result": "passed",
    });
    let report_file = artifacts.join("result.json");
    fs::write(&report_file, serde_json::to_vec_pretty(&report)?)?;

    println!(
        "Smoke test passed: two v1 transfers, exact balances, clean shutdown.\nReport: {}",
        report_file.display()
    );
    Ok(())
}

/// Runs the complete settlement flow on a local validator: load the program into the
/// validator genesis, initialize it, commit two wallets, pay one from the other in
/// the rollup, refuse an uncommitted transfer, an uncommitted exit and an unauthorized
/// exit, then exit both wallets and check every lamport and fee on the cluster.
fn settlement() -> Result<()> {
    cargo(&["build", "--workspace", "--locked"])?;
    cargo(&[
        "build-sbf",
        "--manifest-path",
        "programs/settlement_program/Cargo.toml",
    ])?;

    let binaries = target_directory().join("debug");
    let artifacts = target_directory().join("verification").join("settlement");
    fs::create_dir_all(&artifacts)?;

    let program_so = target_directory()
        .join("deploy")
        .join("settlement_program.so");
    ensure!(
        program_so.exists(),
        "cargo build-sbf did not produce {}",
        program_so.display()
    );

    // The program id is the one in `declare_id!`, so Anchor's runtime check and the
    // client agree. The validator loads the built program at genesis, which needs no
    // private program key in the repository.
    let program_id = settlement_program::ID;
    let authority_path = artifacts.join("authority.json");
    let authority = keypair_at(&authority_path)?;
    let sequencer_path = artifacts.join("sequencer.json");
    let sequencer = keypair_at(&sequencer_path)?;
    let wallet_a_path = artifacts.join("wallet-a.json");
    let wallet_a = keypair_at(&wallet_a_path)?;
    let wallet_b_path = artifacts.join("wallet-b.json");
    let wallet_b = keypair_at(&wallet_b_path)?;
    let wallet_c_path = artifacts.join("wallet-c.json");
    let wallet_c = keypair_at(&wallet_c_path)?;
    let rogue_path = artifacts.join("rogue-sequencer.json");
    let rogue = keypair_at(&rogue_path)?;

    let rpc_port = free_port()?;
    let faucet_port = loop {
        let port = free_port()?;
        if port != rpc_port {
            break port;
        }
    };
    let rpc_url = format!("http://127.0.0.1:{rpc_port}");
    let validator_log = fs::File::create(artifacts.join("validator.log"))?;
    let mut validator = Validator(
        Command::new("solana-test-validator")
            .arg("--reset")
            .arg("--quiet")
            .arg("--ledger")
            .arg(artifacts.join("ledger"))
            .args(["--rpc-port", &rpc_port.to_string()])
            .args(["--faucet-port", &faucet_port.to_string()])
            .arg("--upgradeable-program")
            .arg(program_id.to_string())
            .arg(&program_so)
            .arg(authority.pubkey().to_string())
            .stdout(Stdio::from(validator_log.try_clone()?))
            .stderr(Stdio::from(validator_log))
            .spawn()
            .context("starting solana-test-validator (is the Solana CLI installed?)")?,
    );
    let rpc = RpcClient::new_with_commitment(rpc_url.clone(), CommitmentConfig::confirmed());
    validator.wait_until_ready(&rpc)?;

    for (name, keypair, lamports) in [
        ("authority", &authority, AUTHORITY_LAMPORTS),
        ("wallet A", &wallet_a, WALLET_LAMPORTS),
        ("wallet B", &wallet_b, WALLET_LAMPORTS),
    ] {
        airdrop(&rpc, &keypair.pubkey(), lamports)
            .with_context(|| format!("airdropping to {name}"))?;
    }

    ensure!(
        rpc.get_account(&program_id)?.executable,
        "the settlement program in genesis is not executable"
    );

    let init_signature = parse_signature(&run_client(
        &binaries,
        &[
            "initialize-settlement",
            &authority_path.display().to_string(),
            &sequencer.pubkey().to_string(),
            &program_id.to_string(),
            &rpc_url,
        ],
        "initialize-settlement",
    )?)?;
    let authority_after_init = cluster_balance(&rpc, &authority.pubkey())?;
    let (config, _) = Pubkey::find_program_address(&[b"config"], &program_id);
    let (treasury, _) = Pubkey::find_program_address(&[b"treasury"], &program_id);
    ensure!(
        rpc.get_account(&config)?.owner == program_id,
        "config is not owned by the settlement program"
    );
    let treasury_after_init = cluster_balance(&rpc, &treasury)?;

    let rent = rpc.get_minimum_balance_for_rent_exemption(0)?;
    ensure!(
        cluster_balance(&rpc, &wallet_a.pubkey())? == WALLET_LAMPORTS,
        "wallet A did not receive exactly its airdrop"
    );
    ensure!(
        cluster_balance(&rpc, &wallet_b.pubkey())? == WALLET_LAMPORTS,
        "wallet B did not receive exactly its airdrop"
    );

    let commit_a_signature = parse_signature(&run_client(
        &binaries,
        &[
            "commit-settlement",
            &wallet_a_path.display().to_string(),
            &authority_path.display().to_string(),
            &program_id.to_string(),
            &rpc_url,
        ],
        "commit-settlement for wallet A",
    )?)?;
    let commitment_a = commitment_amount(&rpc, &program_id, &wallet_a.pubkey())?;
    ensure!(
        commitment_a == WALLET_LAMPORTS - rent,
        "wallet A committed {commitment_a} lamports, expected {}",
        WALLET_LAMPORTS - rent
    );
    ensure!(
        cluster_balance(&rpc, &wallet_a.pubkey())? == rent,
        "wallet A did not keep exactly its zero-data rent reserve"
    );

    let commit_b_signature = parse_signature(&run_client(
        &binaries,
        &[
            "commit-settlement",
            &wallet_b_path.display().to_string(),
            &authority_path.display().to_string(),
            &program_id.to_string(),
            &rpc_url,
        ],
        "commit-settlement for wallet B",
    )?)?;
    let commitment_b = commitment_amount(&rpc, &program_id, &wallet_b.pubkey())?;
    ensure!(
        commitment_b == WALLET_LAMPORTS - rent,
        "wallet B committed {commitment_b} lamports, expected {}",
        WALLET_LAMPORTS - rent
    );
    ensure!(
        cluster_balance(&rpc, &wallet_b.pubkey())? == rent,
        "wallet B did not keep exactly its zero-data rent reserve"
    );
    ensure!(
        cluster_balance(&rpc, &treasury)?
            == treasury_after_init
                .checked_add(commitment_a)
                .and_then(|total| total.checked_add(commitment_b))
                .context("treasury balance overflow")?,
        "treasury does not hold exactly the two commitments plus its rent"
    );

    let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let rollup_url = format!("http://{address}");
    let server_log = fs::File::create(artifacts.join("server.log"))?;
    let mut server = Server(
        Command::new(binaries.join("rollup_core"))
            .env("ROLLUP_CLUSTER_URL", &rpc_url)
            .env("ROLLUP_SETTLEMENT_PROGRAM_ID", program_id.to_string())
            .env("ROLLUP_SETTLEMENT_SEQUENCER_KEYPAIR", &sequencer_path)
            .env("ROLLUP_SETTLEMENT_FEE_PAYER_KEYPAIR", &authority_path)
            .env("ROLLUP_BIND", address.to_string())
            .stdout(Stdio::from(server_log.try_clone()?))
            .stderr(Stdio::from(server_log))
            .spawn()
            .context("starting rollup_core")?,
    );
    let http = Client::builder().timeout(Duration::from_secs(30)).build()?;
    server.wait_until_ready(&http, &rollup_url)?;
    let health: Value = http
        .get(format!("{rollup_url}/"))
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(
        health["settlement"] == "configured",
        "rollup did not enable settlement: {health}"
    );

    let local_a_before = rollup_balance(&http, &rollup_url, &wallet_a.pubkey())?;
    let local_b_before = rollup_balance(&http, &rollup_url, &wallet_b.pubkey())?;
    ensure!(
        local_a_before == commitment_a,
        "the rollup did not pull wallet A's committed balance"
    );
    ensure!(
        local_b_before == commitment_b,
        "the rollup did not pull wallet B's committed balance"
    );

    let receipt: Value = serde_json::from_str(&run_client(
        &binaries,
        &[
            &wallet_a_path.display().to_string(),
            &wallet_b.pubkey().to_string(),
            &SETTLEMENT_TRANSFER_LAMPORTS.to_string(),
            &rollup_url,
        ],
        "rollup transfer",
    )?)?;
    ensure!(receipt["status"] == "executed", "receipt: {receipt}");
    ensure!(receipt["settlement"] == "configured", "receipt: {receipt}");
    let rollup_fee = receipt["fee"]
        .as_u64()
        .context("rollup receipt has no fee")?;
    ensure!(
        rollup_fee == ROLLUP_FEE_LAMPORTS,
        "rollup fee is {rollup_fee}, expected {ROLLUP_FEE_LAMPORTS}"
    );
    let local_a_after = rollup_balance(&http, &rollup_url, &wallet_a.pubkey())?;
    let local_b_after = rollup_balance(&http, &rollup_url, &wallet_b.pubkey())?;
    ensure!(
        local_a_after
            == commitment_a
                .checked_sub(SETTLEMENT_TRANSFER_LAMPORTS)
                .and_then(|balance| balance.checked_sub(rollup_fee))
                .context("wallet A local balance underflow")?,
        "wallet A's local balance is wrong after the transfer"
    );
    ensure!(
        local_b_after
            == commitment_b
                .checked_add(SETTLEMENT_TRANSFER_LAMPORTS)
                .context("wallet B local balance overflow")?,
        "wallet B's local balance is wrong after the transfer"
    );

    let mut uncommitted_transfer = Command::new(binaries.join("rollup_client"));
    uncommitted_transfer
        .arg(&wallet_a_path)
        .arg(wallet_c.pubkey().to_string())
        .arg(SETTLEMENT_TRANSFER_LAMPORTS.to_string())
        .arg(&rollup_url);
    let uncommitted_transfer_output = uncommitted_transfer
        .output()
        .context("running a transfer to an uncommitted wallet")?;
    ensure!(
        !uncommitted_transfer_output.status.success(),
        "a transfer to an uncommitted wallet was allowed"
    );
    let uncommitted_transfer_error = String::from_utf8_lossy(&uncommitted_transfer_output.stderr);
    ensure!(
        uncommitted_transfer_error.contains("has not committed lamports"),
        "the uncommitted transfer failed for the wrong reason: {uncommitted_transfer_error}"
    );
    ensure!(
        rollup_balance(&http, &rollup_url, &wallet_a.pubkey())? == local_a_after,
        "the refused uncommitted transfer changed wallet A's balance"
    );

    let (uncommitted_status, uncommitted_body) =
        rollup_exit(&http, &rollup_url, &wallet_c.pubkey())?;
    ensure!(
        uncommitted_status == StatusCode::UNPROCESSABLE_ENTITY,
        "an uncommitted exit returned {uncommitted_status}: {uncommitted_body}"
    );
    ensure!(
        uncommitted_body["error"]
            .as_str()
            .is_some_and(|error| error.contains("not active")),
        "an uncommitted exit returned the wrong error: {uncommitted_body}"
    );

    let mut rogue_exit = Command::new(binaries.join("rollup_client"));
    rogue_exit
        .args(["exit-settlement"])
        .arg(wallet_b.pubkey().to_string())
        .arg(&rogue_path)
        .arg(&authority_path)
        .arg(program_id.to_string())
        .arg(&rpc_url)
        .arg(local_b_after.to_string());
    let rogue_output = rogue_exit.output().context("running the rogue exit")?;
    ensure!(
        !rogue_output.status.success(),
        "a rogue sequencer was allowed to settle"
    );
    let rogue_error = String::from_utf8_lossy(&rogue_output.stderr);
    ensure!(
        rogue_error.contains("UnauthorizedSequencer"),
        "the rogue exit failed for the wrong reason: {rogue_error}"
    );
    ensure!(
        rollup_balance(&http, &rollup_url, &wallet_b.pubkey())? == local_b_after,
        "the refused rogue exit changed wallet B's rollup balance"
    );

    let treasury_before_b = cluster_balance(&rpc, &treasury)?;
    let (exit_b_status, exit_b_body) = rollup_exit(&http, &rollup_url, &wallet_b.pubkey())?;
    ensure!(
        exit_b_status == StatusCode::OK,
        "wallet B's exit returned {exit_b_status}: {exit_b_body}"
    );
    let exit_b_signature = parse_signature(
        exit_b_body["signature"]
            .as_str()
            .context("wallet B's exit has no signature")?,
    )?;
    let wallet_b_onchain = rpc.get_account(&wallet_b.pubkey())?;
    ensure!(
        wallet_b_onchain.owner == solana_system_interface::program::ID,
        "wallet B was not returned to System ownership"
    );
    ensure!(
        wallet_b_onchain.data.is_empty(),
        "wallet B still has data after its exit"
    );
    let expected_wallet_b_lamports = rent
        .checked_add(local_b_after)
        .context("wallet B balance overflow")?;
    ensure!(
        wallet_b_onchain.lamports == expected_wallet_b_lamports,
        "wallet B received {} lamports on the cluster, expected {expected_wallet_b_lamports} (its rent reserve plus {local_b_after})",
        wallet_b_onchain.lamports
    );
    let treasury_after_b = cluster_balance(&rpc, &treasury)?;
    ensure!(
        treasury_before_b
            .checked_sub(local_b_after)
            .context("treasury did not hold wallet B's balance")?
            == treasury_after_b,
        "the treasury did not pay exactly wallet B's balance"
    );
    let (commitment_b_account, _) =
        Pubkey::find_program_address(&[b"commitment", wallet_b.pubkey().as_ref()], &program_id);
    ensure!(
        rpc.get_account(&commitment_b_account).is_err(),
        "wallet B's commitment was not closed"
    );

    let treasury_before_a = cluster_balance(&rpc, &treasury)?;
    let (exit_a_status, exit_a_body) = rollup_exit(&http, &rollup_url, &wallet_a.pubkey())?;
    ensure!(
        exit_a_status == StatusCode::OK,
        "wallet A's exit returned {exit_a_status}: {exit_a_body}"
    );
    let exit_a_signature = parse_signature(
        exit_a_body["signature"]
            .as_str()
            .context("wallet A's exit has no signature")?,
    )?;
    let wallet_a_onchain = rpc.get_account(&wallet_a.pubkey())?;
    ensure!(
        wallet_a_onchain.owner == solana_system_interface::program::ID,
        "wallet A was not returned to System ownership"
    );
    ensure!(
        wallet_a_onchain.data.is_empty(),
        "wallet A still has data after its exit"
    );
    let expected_wallet_a_lamports = rent
        .checked_add(local_a_after)
        .context("wallet A balance overflow")?;
    ensure!(
        wallet_a_onchain.lamports == expected_wallet_a_lamports,
        "wallet A received {} lamports on the cluster, expected {expected_wallet_a_lamports} (its rent reserve plus {local_a_after})",
        wallet_a_onchain.lamports
    );
    let treasury_after_a = cluster_balance(&rpc, &treasury)?;
    ensure!(
        treasury_before_a
            .checked_sub(local_a_after)
            .context("treasury did not hold wallet A's balance")?
            == treasury_after_a,
        "the treasury did not pay exactly wallet A's balance"
    );
    let (commitment_a_account, _) =
        Pubkey::find_program_address(&[b"commitment", wallet_a.pubkey().as_ref()], &program_id);
    ensure!(
        rpc.get_account(&commitment_a_account).is_err(),
        "wallet A's commitment was not closed"
    );
    ensure!(
        treasury_after_a
            == treasury_after_init
                .checked_add(rollup_fee)
                .context("treasury balance overflow")?,
        "the treasury did not keep exactly the rollup fee on top of its rent"
    );
    ensure!(
        wallet_a_onchain
            .lamports
            .checked_add(wallet_b_onchain.lamports)
            .context("wallet balance overflow")?
            == commitment_a
                .checked_add(commitment_b)
                .and_then(|total| total.checked_sub(rollup_fee))
                .and_then(|total| total.checked_add(rent.checked_mul(2)?))
                .context("committed balance underflow")?,
        "the wallets did not receive the committed lamports minus the rollup fee plus their rent reserves"
    );

    for (name, signature) in [
        ("initialize", &init_signature),
        ("commit A", &commit_a_signature),
        ("commit B", &commit_b_signature),
        ("exit A", &exit_a_signature),
        ("exit B", &exit_b_signature),
    ] {
        ensure!(
            rpc.confirm_transaction(signature)
                .with_context(|| format!("confirming {name}"))?,
            "{name} did not confirm on the cluster"
        );
    }

    let cluster_fees = CLUSTER_SIGNATURES_AFTER_INIT
        .checked_mul(CLUSTER_FEE_PER_SIGNATURE)
        .context("cluster fee overflow")?;
    let expected_authority = authority_after_init
        .checked_sub(cluster_fees)
        .context("authority balance underflow")?;
    ensure!(
        cluster_balance(&rpc, &authority.pubkey())? == expected_authority,
        "the fee payer did not pay exactly {cluster_fees} lamports of settlement fees"
    );

    let exit_code = server.terminate()?;
    ensure!(exit_code == 0, "SIGTERM shutdown exited with {exit_code}");

    let report = json!({
        "command": "cargo xtask settlement",
        "scope": "Local validator, real rollup server and client, Anchor program loaded at genesis",
        "program_id": program_id.to_string(),
        "wallets": {
            "a": wallet_a.pubkey().to_string(),
            "b": wallet_b.pubkey().to_string(),
            "uncommitted": wallet_c.pubkey().to_string(),
            "rogue_sequencer": rogue.pubkey().to_string(),
        },
        "commitments": {"a": commitment_a, "b": commitment_b},
        "rollup_transfer": {
            "lamports": SETTLEMENT_TRANSFER_LAMPORTS,
            "fee": rollup_fee,
            "receipt": receipt,
        },
        "rollup_balances": {
            "a_before": local_a_before,
            "b_before": local_b_before,
            "a_after": local_a_after,
            "b_after": local_b_after,
        },
        "cluster_final": {
            "a": wallet_a_onchain.lamports,
            "b": wallet_b_onchain.lamports,
            "treasury": treasury_after_a,
            "authority": cluster_balance(&rpc, &authority.pubkey())?,
        },
        "cluster_fees": {
            "per_signature": CLUSTER_FEE_PER_SIGNATURE,
            "signatures_after_initialize": CLUSTER_SIGNATURES_AFTER_INIT,
            "total_after_initialize": cluster_fees,
        },
        "refusals": {
            "uncommitted_transfer": uncommitted_transfer_error.trim(),
            "uncommitted_exit": uncommitted_body,
            "unauthorized_exit": rogue_error.trim(),
        },
        "result": "passed",
    });
    let report_file = artifacts.join("result.json");
    fs::write(&report_file, serde_json::to_vec_pretty(&report)?)?;

    println!(
        "Settlement test passed: two commits, one rollup transfer, two exits, three refusals, exact fees.\nReport: {}",
        report_file.display()
    );
    Ok(())
}

fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn keypair_at(path: &Path) -> Result<Keypair> {
    if path.exists() {
        return read_keypair_file(path)
            .map_err(|error| anyhow::anyhow!("reading {}: {error}", path.display()));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let keypair = Keypair::new();
    write_keypair_file(&keypair, path)
        .map_err(|error| anyhow::anyhow!("writing {}: {error}", path.display()))?;
    Ok(keypair)
}

fn airdrop(rpc: &RpcClient, address: &Pubkey, lamports: u64) -> Result<()> {
    let signature = rpc
        .request_airdrop(address, lamports)
        .context("requesting an airdrop")?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if rpc.confirm_transaction(&signature)? {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "airdrop confirmation timed out");
        thread::sleep(Duration::from_millis(100));
    }
}

fn cluster_balance(rpc: &RpcClient, address: &Pubkey) -> Result<u64> {
    Ok(rpc.get_account(address)?.lamports)
}

fn commitment_amount(rpc: &RpcClient, program_id: &Pubkey, wallet: &Pubkey) -> Result<u64> {
    let (commitment, _) =
        Pubkey::find_program_address(&[b"commitment", wallet.as_ref()], program_id);
    let account = rpc.get_account(&commitment)?;
    ensure!(
        account.data.len() >= 49 && account.data[48] == 1,
        "the wallet has no active commitment"
    );
    Ok(u64::from_le_bytes(
        account.data[40..48]
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid commitment amount"))?,
    ))
}

fn parse_signature(text: &str) -> Result<Signature> {
    text.trim()
        .parse()
        .with_context(|| format!("parsing signature {text:?}"))
}

fn rollup_balance(http: &Client, url: &str, address: &Pubkey) -> Result<u64> {
    let account: Value = http
        .get(format!("{url}/get_account/{address}"))
        .send()?
        .error_for_status()?
        .json()?;
    account["lamports"]
        .as_u64()
        .context("the rollup returned no lamport balance")
}

fn rollup_exit(http: &Client, url: &str, address: &Pubkey) -> Result<(StatusCode, Value)> {
    let response = http
        .post(format!("{url}/exit"))
        .json(&json!({"address": address.to_string()}))
        .send()?;
    let status = response.status();
    let body = response.json().context("reading the exit response")?;
    Ok((status, body))
}

fn run_client(binaries: &Path, arguments: &[&str], description: &str) -> Result<String> {
    let mut command = Command::new(binaries.join("rollup_client"));
    command.args(arguments);
    run_captured(&mut command, description)
}

fn run_captured(command: &mut Command, description: &str) -> Result<String> {
    let output = command
        .output()
        .with_context(|| format!("running {description}"))?;
    ensure!(
        output.status.success(),
        "{description} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives inside the workspace")
}

fn target_directory() -> PathBuf {
    env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"))
}

fn cargo(arguments: &[&str]) -> Result<()> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    println!("$ cargo {}", arguments.join(" "));

    let status = Command::new(cargo)
        .args(arguments)
        .current_dir(workspace_root())
        .status()
        .context("running cargo")?;
    ensure!(status.success(), "cargo {} failed", arguments.join(" "));
    Ok(())
}

/// A local validator; it is stopped when the task ends or a check fails.
struct Validator(Child);

impl Validator {
    fn wait_until_ready(&mut self, rpc: &RpcClient) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(status) = self.0.try_wait()? {
                bail!("solana-test-validator exited before it was ready: {status}");
            }
            if rpc.get_health().is_ok() {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "solana-test-validator readiness timed out"
            );
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Validator {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// The running rollup server; it is killed if a check fails before `terminate`.
struct Server(Child);

impl Server {
    fn wait_until_ready(&mut self, http: &Client, url: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.0.try_wait()? {
                bail!("rollup_core exited before it was ready: {status}; see server.log");
            }
            if http
                .get(url)
                .send()
                .is_ok_and(|response| response.status().is_success())
            {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "rollup_core readiness timed out");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn terminate(&mut self) -> Result<i32> {
        let signalled = Command::new("kill")
            .arg("-TERM")
            .arg(self.0.id().to_string())
            .status()
            .context("sending SIGTERM")?;
        ensure!(signalled.success(), "could not signal rollup_core");

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.0.try_wait()? {
                return status.code().context("rollup_core was killed by a signal");
            }
            ensure!(Instant::now() < deadline, "rollup_core ignored SIGTERM");
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
