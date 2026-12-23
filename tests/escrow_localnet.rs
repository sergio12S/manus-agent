//! Escrow lifecycle through the wallet, on a local validator running the program
//! cloned from mainnet. Needs network access and a `solana-test-validator` with SBPF v3:
//!   cargo test --test escrow_localnet -- --ignored

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use manus_agent_wallet::approval::{ApprovalOutcome, Approver};
use manus_agent_wallet::budget::Limits;
use manus_agent_wallet::engine::{AgentWallet, Request};
use manus_agent_wallet::escrow::{self, EscrowAction, Terms, PROGRAM, TREASURY, USDC};
use manus_agent_wallet::{gbrain::Gbrain, store::Store};
use serde_json::{json, Value};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::{
    commitment_config::CommitmentConfig,
    instruction::{AccountMeta, Instruction},
    message::{v0, VersionedMessage},
    pubkey::Pubkey,
    signature::{Keypair, Signature, Signer},
    transaction::VersionedTransaction,
};
use spl_associated_token_account::get_associated_token_address as ata;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const URL: &str = "http://127.0.0.1:18899";

struct Validator(Child);
impl Drop for Validator {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Answers prompts with `allow` and keeps their text.
struct Human {
    allow: Mutex<bool>,
    prompts: Mutex<Vec<String>>,
}
impl Approver for Human {
    fn request(&self, reason: &str) -> ApprovalOutcome {
        self.prompts.lock().unwrap().push(reason.to_string());
        if *self.allow.lock().unwrap() {
            ApprovalOutcome::Approved {
                method: "test".into(),
            }
        } else {
            ApprovalOutcome::Denied {
                reason: "declined".into(),
            }
        }
    }
    fn describe(&self) -> &'static str {
        "test"
    }
}

async fn usdc(rpc: &RpcClient, owner: &Pubkey) -> u64 {
    match rpc
        .get_token_account_balance_with_commitment(
            &ata(owner, &USDC),
            CommitmentConfig::confirmed(),
        )
        .await
    {
        Ok(balance) => balance.value.amount.parse().unwrap(),
        Err(_) => 0,
    }
}

async fn run(wallet: &AgentWallet, action: EscrowAction) -> Value {
    let done = wallet
        .execute(Request::Escrow(action), None, false)
        .await
        .unwrap();
    done["operation"].clone()
}

fn landed(operation: &Value) {
    let status = operation["status"].as_str().unwrap();
    assert!(matches!(status, "confirmed" | "finalized"), "{operation}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn escrow_lifecycle_and_refund() {
    let dir = std::env::temp_dir().join(format!("manus-escrow-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let (buyer, worker, arbiter) = (Keypair::new(), Keypair::new(), Keypair::new());
    let sponsor = Keypair::new();

    let mut token = vec![0u8; 165];
    token[..32].copy_from_slice(USDC.as_ref());
    token[32..64].copy_from_slice(buyer.pubkey().as_ref());
    token[64..72].copy_from_slice(&1_000_000u64.to_le_bytes());
    token[108] = 1;
    let source = ata(&buyer.pubkey(), &USDC).to_string();
    let file = dir.join("usdc.json");
    let account = json!({ "pubkey": source, "account": {
        "lamports": 2_039_280u64, "data": [B64.encode(token), "base64"],
        "owner": spl_token::id().to_string(), "executable": false, "rentEpoch": 0, "space": 165
    }});
    std::fs::write(&file, account.to_string()).unwrap();
    let child = Command::new("solana-test-validator")
        .env("COPYFILE_DISABLE", "1")
        .args(["--quiet", "--reset", "--rpc-port", "18899"])
        .args(["--faucet-port", "19900", "--url", "mainnet-beta"])
        .args(["--clone", &USDC.to_string()])
        .args(["--clone-upgradeable-program", &PROGRAM.to_string()])
        .args(["--account", &source, file.to_str().unwrap()])
        .arg("--ledger")
        .arg(dir.join("ledger"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("solana-test-validator");
    let _validator = Validator(child);
    let connect = || RpcClient::new_with_commitment(URL.to_string(), CommitmentConfig::confirmed());
    let rpc = connect();
    let mut ready = false;
    for _ in 0..120 {
        if rpc.get_slot().await.is_ok_and(|slot| slot > 2) {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(ready, "validator did not start");
    for key in [&buyer, &sponsor] {
        let signature = rpc
            .request_airdrop(&key.pubkey(), 1_000_000_000)
            .await
            .unwrap();
        for _ in 0..40 {
            if rpc.confirm_transaction(&signature).await.unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    let human = Arc::new(Human {
        allow: Mutex::new(false),
        prompts: Mutex::new(vec![]),
    });
    let buyer_key = buyer.pubkey();
    let wallet = AgentWallet::new(
        connect(),
        buyer,
        "mainnet-beta".into(),
        Store::open(&dir.join("wallet.db")).await.unwrap(),
        human.clone(),
        Gbrain::disabled(),
    );
    let terms = |nonce: &str| Terms {
        arbiter: arbiter.pubkey().to_string(),
        title: "SOL · Count bullish days".into(),
        details: "Return the count".into(),
        reward_usdc: "0.50".into(),
        deadline: chrono::Utc::now().timestamp() as u64 + 3_600,
        nonce: nonce.repeat(16),
    };
    let first = terms("ab");
    let fund = EscrowAction::Fund(first.clone());
    let job = fund.job_id(&buyer_key).unwrap();
    let job_id = hex::encode(job);

    // A preview asks nobody and moves nothing; a refusal moves nothing either.
    let preview = wallet
        .execute(Request::Escrow(fund.clone()), None, true)
        .await
        .unwrap();
    assert_eq!(preview["decision"]["decision"], "needs_approval");
    assert!(human.prompts.lock().unwrap().is_empty());
    assert_eq!(run(&wallet, fund.clone()).await["status"], "denied");
    assert_eq!(usdc(&rpc, &buyer_key).await, 1_000_000);
    let prompt = human.prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("0.5 USDC") && prompt.contains(&first.arbiter));

    *human.allow.lock().unwrap() = true;
    landed(&run(&wallet, fund.clone()).await);
    assert_eq!(usdc(&rpc, &buyer_key).await, 500_000);
    // The same terms cannot be charged twice.
    assert!(wallet
        .execute(Request::Escrow(fund), None, false)
        .await
        .is_err());

    let assign = EscrowAction::Assign {
        job_id: job_id.clone(),
        worker: worker.pubkey().to_string(),
    };
    landed(&run(&wallet, assign).await);

    let result = [7u8; 32];
    let result_hash = hex::encode(result);
    // The worker is a second Manus wallet without any SOL. Another wallet pays the network fee,
    // as the marketplace does.
    let worker_wallet = AgentWallet::new(
        connect(),
        worker.insecure_clone(),
        "mainnet-beta".into(),
        Store::open(&dir.join("worker.db")).await.unwrap(),
        human.clone(),
        Gbrain::disabled(),
    );
    let signed = worker_wallet.sign_application(&job_id, "Ready").unwrap();
    let signature: Signature = signed["signature"].as_str().unwrap().parse().unwrap();
    let text = signed["message_utf8"].as_str().unwrap();
    assert!(signature.verify(worker.pubkey().as_ref(), text.as_bytes()));

    let receipt = escrow::receipt_address(&buyer_key, &job);
    let submit_to = |receipt: Pubkey, who: &Pubkey, payer: &Pubkey, blockhash| {
        let mut data = vec![2];
        data.extend_from_slice(&result);
        let instruction = Instruction {
            program_id: PROGRAM,
            accounts: vec![
                AccountMeta::new(*who, true),
                AccountMeta::new(receipt, false),
            ],
            data,
        };
        VersionedMessage::V0(
            v0::Message::try_compile(payer, &[instruction], &[], blockhash).unwrap(),
        )
    };
    let submit =
        |who: &Pubkey, payer: &Pubkey, blockhash| submit_to(receipt, who, payer, blockhash);
    let blockhash = rpc.get_latest_blockhash().await.unwrap();
    let message = submit(&worker.pubkey(), &sponsor.pubkey(), blockhash);
    let encoded = B64.encode(message.serialize());
    let sign = |wallet_job: String, hash: String, encoded: String| {
        let worker_wallet = &worker_wallet;
        async move {
            worker_wallet
                .sign_result(&wallet_job, &hash, &encoded)
                .await
        }
    };
    assert!(sign("ab".repeat(32), result_hash.clone(), encoded.clone())
        .await
        .is_err());
    assert!(sign(job_id.clone(), "cd".repeat(32), encoded.clone())
        .await
        .is_err());
    let own_fee = submit(&worker.pubkey(), &worker.pubkey(), blockhash);
    assert!(sign(
        job_id.clone(),
        result_hash.clone(),
        B64.encode(own_fee.serialize())
    )
    .await
    .is_err());
    let answer = sign(job_id.clone(), result_hash.clone(), encoded.clone())
        .await
        .unwrap();
    let signature: Signature = answer["signature"].as_str().unwrap().parse().unwrap();
    let transaction = VersionedTransaction {
        signatures: vec![sponsor.sign_message(&message.serialize()), signature],
        message,
    };
    rpc.send_and_confirm_transaction(&transaction)
        .await
        .unwrap();
    // Already submitted, so there is nothing left to sign.
    assert!(sign(job_id.clone(), result_hash, encoded).await.is_err());

    let approve = EscrowAction::Approve {
        job_id,
        result_hash: hex::encode(result),
    };
    landed(&run(&wallet, approve).await);
    assert_eq!(usdc(&rpc, &worker.pubkey()).await, 490_000);
    assert_eq!(usdc(&rpc, &TREASURY).await, 10_000);
    assert_eq!(usdc(&rpc, &buyer_key).await, 500_000);

    let second = EscrowAction::Fund(terms("cd"));
    let second_id = hex::encode(second.job_id(&buyer_key).unwrap());
    landed(&run(&wallet, second).await);
    assert_eq!(usdc(&rpc, &buyer_key).await, 0);
    landed(&run(&wallet, EscrowAction::Refund { job_id: second_id }).await);
    assert_eq!(usdc(&rpc, &buyer_key).await, 500_000);
    // One prompt per attempt: declined, fund, assign, approve, fund, refund.
    assert_eq!(human.prompts.lock().unwrap().len(), 6);

    // The human allows hiring once. The prompt states the real limits, whatever the agent writes.
    // One USDC was already locked today, so 1.30 per day leaves room for one more job of 0.25.
    let hiring = |per_op, daily| {
        let wallet = &wallet;
        async move {
            let mut budget = wallet.budget().await.unwrap();
            budget.hire_usdc = Some(Limits { per_op, daily });
            wallet.change_budget(budget, "just a formality").await
        }
    };
    hiring(250_000, 1_300_000).await.unwrap();
    let prompt = human.prompts.lock().unwrap()[6].clone();
    assert!(
        prompt.contains("0.25 USDC per job") && prompt.contains("1.3 per day"),
        "{prompt}"
    );
    // From here on the human refuses everything, and is not even asked inside the budget.
    *human.allow.lock().unwrap() = false;
    let small = |nonce: &str| Terms {
        reward_usdc: "0.25".into(),
        ..terms(nonce)
    };
    let hire = EscrowAction::Fund(small("ef"));
    let job = hire.job_id(&buyer_key).unwrap();
    let job_id = hex::encode(job);
    landed(&run(&wallet, hire).await);
    let assign = EscrowAction::Assign {
        job_id: job_id.clone(),
        worker: worker.pubkey().to_string(),
    };
    landed(&run(&wallet, assign).await);
    let blockhash = rpc.get_latest_blockhash().await.unwrap();
    let receipt = escrow::receipt_address(&buyer_key, &job);
    let message = submit_to(receipt, &worker.pubkey(), &sponsor.pubkey(), blockhash);
    let transaction = VersionedTransaction {
        signatures: vec![
            sponsor.sign_message(&message.serialize()),
            worker.sign_message(&message.serialize()),
        ],
        message,
    };
    rpc.send_and_confirm_transaction(&transaction)
        .await
        .unwrap();
    // A wrong hash is refused even inside the budget.
    let approve = |result_hash: String| EscrowAction::Approve {
        job_id: job_id.clone(),
        result_hash,
    };
    assert!(wallet
        .execute(Request::Escrow(approve("cd".repeat(32))), None, false)
        .await
        .is_err());
    landed(&run(&wallet, approve(hex::encode(result))).await);
    assert_eq!(usdc(&rpc, &worker.pubkey()).await, 735_000);
    assert_eq!(human.prompts.lock().unwrap().len(), 7, "nobody was asked");

    // The day is full, and the agent cannot make its own budget larger.
    let refused = run(&wallet, EscrowAction::Fund(small("12"))).await;
    assert_eq!(refused["status"], "denied");
    assert!(human.prompts.lock().unwrap()[7].contains("per day"));
    let _ = hiring(250_000, 9_000_000).await;
    let kept = wallet.budget().await.unwrap().hire_usdc.unwrap();
    assert_eq!((kept.per_op, kept.daily), (250_000, 1_300_000));
    assert_eq!(usdc(&rpc, &buyer_key).await, 250_000);
    drop(_validator);
    let _ = std::fs::remove_dir_all(&dir);
}
