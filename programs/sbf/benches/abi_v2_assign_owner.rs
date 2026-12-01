//! Measures the round-trip cost of the ABIv2 `sol_assign_owner` syscall:
//! leaving the VM, running the syscall body, and returning to the VM.
//!
//! On x86_64 the program runs in the JIT; elsewhere it runs in the interpreter.
//!
//! Build the program and run:
//!
//! ```text
//! cd programs/sbf
//! cargo-build-sbf --arch v3 --abi-v2 --manifest-path rust/abi_v2_assign_owner_bench/Cargo.toml
//! SBF_OUT_DIR=target/deploy cargo bench --features=abi-v2,syscall-timing --bench abi_v2_assign_owner
//! ```
//!
//! Optional environment variables:
//! * `ASSIGN_OWNER_BENCH_ROUNDS`: number of transactions (default 500)
//! * `ASSIGN_OWNER_BENCH_ACCOUNTS`: accounts per transaction (default 24)

use {
    solana_account::{AccountSharedData, ReadableAccount},
    solana_client_traits::SyncClient,
    solana_instruction::{AccountMeta, Instruction},
    solana_keypair::Keypair,
    solana_message::Message,
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank::Bank,
        bank_client::BankClient,
        genesis_utils::{GenesisConfigInfo, create_genesis_config_with_default_rent},
        loader_utils::load_upgradeable_program_and_advance_slot,
    },
    solana_signer::Signer,
    solana_svm::transaction_processor::ExecutionRecordingConfig,
    solana_svm_timings::ExecuteTimings,
    solana_syscalls::syscall_timing,
    solana_transaction::Transaction,
    std::{collections::BTreeMap, sync::Arc},
};

const TAG_WARMUP: u64 = 0;
const TAG_BASELINE: u64 = 1;
const TAG_ASSIGN_CHANGE: u64 = 2;
const TAG_ASSIGN_SAME: u64 = 3;
const TAG_TRIVIAL: u64 = 4;

const MINT_LAMPORTS: u64 = 1_000_000_000_000_000;
const ACCOUNT_LAMPORTS: u64 = 1_000_000_000;

fn env_or(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn execute(bank: &Bank, tx: Transaction) -> Vec<String> {
    let batch = bank.prepare_batch_for_tests(vec![tx]);
    let mut results = bank
        .load_execute_and_commit_transactions(
            &batch,
            ExecutionRecordingConfig {
                enable_cpi_recording: false,
                enable_log_recording: true,
                enable_return_data_recording: false,
                enable_transaction_balance_recording: false,
            },
            &mut ExecuteTimings::default(),
            None,
        )
        .0;
    let committed = results.pop().unwrap().expect("transaction was not committed");
    let logs = committed.log_messages.unwrap_or_default();
    if let Err(err) = committed.status {
        panic!("transaction failed: {err:?}\n{}", logs.join("\n"));
    }
    logs
}

struct Stats {
    n: usize,
    min: f64,
    p10: f64,
    median: f64,
    p90: f64,
    p99: f64,
    mean: f64,
}

fn stats(mut v: Vec<f64>) -> Stats {
    assert!(!v.is_empty());
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    Stats {
        n: v.len(),
        min: v[0],
        p10: q(0.10),
        median: q(0.50),
        p90: q(0.90),
        p99: q(0.99),
        mean: v.iter().sum::<f64>() / v.len() as f64,
    }
}

fn print_row(label: &str, s: &Stats) {
    println!(
        "{label:<38} {:>7} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>9.1}",
        s.n, s.min, s.p10, s.median, s.p90, s.p99, s.mean
    );
}

fn main() {
    let rounds = env_or("ASSIGN_OWNER_BENCH_ROUNDS", 500);
    let accounts_per_tx = env_or("ASSIGN_OWNER_BENCH_ACCOUNTS", 24);

    let GenesisConfigInfo {
        genesis_config,
        mint_keypair,
        ..
    } = create_genesis_config_with_default_rent(MINT_LAMPORTS);
    let (bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
    let mut bank_client = BankClient::new_shared(bank.clone());
    let authority_keypair = Keypair::new();
    let (bank, program_id) = load_upgradeable_program_and_advance_slot(
        &mut bank_client,
        &bank_forks,
        &mint_keypair,
        &authority_keypair,
        "solana_sbf_rust_abi_v2_assign_owner_bench",
    );
    // Make sure the program is deployed and visible before measuring.
    assert!(bank_client.get_account(&program_id).unwrap().is_some());

    let new_owner = Pubkey::new_unique();
    let ticks_per_ns = syscall_timing::calibrate_ticks_per_ns();

    let mut per_tag: BTreeMap<u64, Vec<f64>> = BTreeMap::new();
    // Per-account paired differences: (assign - baseline) measured back to back.
    let mut paired_change = Vec::new();
    let mut paired_same = Vec::new();
    let mut paired_trivial = Vec::new();

    for round in 0..rounds {
        let keys: Vec<Pubkey> = (0..accounts_per_tx).map(|_| Pubkey::new_unique()).collect();
        for key in &keys {
            let account = AccountSharedData::create_from_existing_shared_data(
                ACCOUNT_LAMPORTS,
                Arc::new(Vec::new()),
                program_id,
                false,
                0,
            );
            bank.store_account(key, &account);
        }
        let metas = keys.iter().map(|k| AccountMeta::new(*k, false)).collect();
        let ix = Instruction::new_with_bytes(program_id, new_owner.as_ref(), metas);
        let message = Message::new(&[ix], Some(&mint_keypair.pubkey()));
        let tx = Transaction::new(&[&mint_keypair], message, bank.last_blockhash());

        syscall_timing::clear_stamps();
        let logs = execute(&bank, tx);
        let stamps = syscall_timing::take_stamps();
        assert!(
            !stamps.is_empty(),
            "no timestamps recorded; was the program executed on this thread?\n{}",
            logs.join("\n")
        );
        if round == 0 {
            for key in &keys {
                assert_eq!(bank.get_account(key).unwrap().owner(), &new_owner);
            }
        }

        assert_eq!(stamps.len() % 2, 0);
        let mut account_deltas: BTreeMap<u64, f64> = BTreeMap::new();
        for pair in stamps.chunks_exact(2) {
            let (tag, t0) = pair[0];
            let (tag1, t1) = pair[1];
            assert_eq!(tag, tag1, "unbalanced timestamps");
            if tag == TAG_WARMUP {
                continue;
            }
            let ns = t1.wrapping_sub(t0) as f64 / ticks_per_ns;
            per_tag.entry(tag).or_default().push(ns);
            account_deltas.insert(tag, ns);
            if tag == TAG_TRIVIAL {
                // Last interval recorded for this account.
                let base = account_deltas[&TAG_BASELINE];
                paired_change.push(account_deltas[&TAG_ASSIGN_CHANGE] - base);
                paired_same.push(account_deltas[&TAG_ASSIGN_SAME] - base);
                paired_trivial.push(account_deltas[&TAG_TRIVIAL] - base);
                account_deltas.clear();
            }
        }
    }

    println!();
    println!(
        "sol_assign_owner round-trip benchmark ({}; {} txs x {} accounts)",
        if cfg!(target_arch = "x86_64") {
            "x86_64, JIT, rdtsc"
        } else {
            "non-x86_64, interpreter, Instant"
        },
        rounds,
        accounts_per_tx
    );
    if cfg!(target_arch = "x86_64") {
        println!("TSC calibrated at {ticks_per_ns:.3} ticks/ns");
    }
    println!();
    println!("Raw intervals between two sol_bench_timestamp calls (ns):");
    println!(
        "{:<38} {:>7} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "", "n", "min", "p10", "median", "p90", "p99", "mean"
    );
    let names = [
        (TAG_BASELINE, "baseline (empty)"),
        (TAG_ASSIGN_CHANGE, "assign_owner (owner changes)"),
        (TAG_ASSIGN_SAME, "assign_owner (same owner)"),
        (TAG_TRIVIAL, "sol_remaining_compute_units"),
    ];
    for (tag, name) in names {
        print_row(name, &stats(per_tag[&tag].clone()));
    }
    println!();
    println!("Net syscall round trip = interval - baseline (paired per account, ns):");
    print_row("assign_owner (owner changes)", &stats(paired_change));
    print_row("assign_owner (same owner)", &stats(paired_same));
    print_row("sol_remaining_compute_units", &stats(paired_trivial));
}
