//! Buyer and worker sides of the Manus marketplace escrow.
//!
//! The wallet builds every instruction from the job terms or from the on-chain
//! receipt. It never signs bytes supplied by the marketplace server, and it checks
//! that the deployed program is the build this module was written against.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::{
    account::Account,
    commitment_config::CommitmentConfig,
    instruction::{AccountMeta, Instruction},
    message::VersionedMessage,
    pubkey,
    pubkey::Pubkey,
};
use spl_associated_token_account::{
    get_associated_token_address, instruction::create_associated_token_account_idempotent,
};
use std::str::FromStr;

use crate::budget::{format_units, parse_units};

pub const PROGRAM: Pubkey = pubkey!("2tTRbWRfbhropfzuLyjcjnqDeKeyw1jEXMTKYCS3UZ8V");
pub const TREASURY: Pubkey = pubkey!("8vLghUcHrLQQqRLmQvBEy95sPT2F5Rh3J6BCYkiFquMi");
pub const USDC: Pubkey = pubkey!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
const LOADER: Pubkey = pubkey!("BPFLoaderUpgradeab1e11111111111111111111111");
/// SHA-256 of the reviewed program builds. The second one limits the buyer's review to three days,
/// the third one gives the arbiter of a dispute 14 days.
const BUILDS: [&str; 3] = [
    "5f379d96d2943b94fc337de997f2f5b80b069eab5af5672c967192563794ac3c",
    "2d09d0552db3506b53a1841ed941e43861a8dc3506a68e6ba40e0c6fe878d1e1",
    "91e7fedec0b537cb23081e86ad35ad2cca8643e8d2b76b432442d4c579495470",
];
const RECEIPT_LEN: usize = 177;
const MAX_DEADLINE_SECS: u64 = 30 * 86_400;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum EscrowAction {
    /// Lock the reward for a new job.
    Fund(Terms),
    /// Choose the worker of an open job.
    Assign { job_id: String, worker: String },
    /// Pay the worker 98% and the marketplace 2%.
    Approve { job_id: String, result_hash: String },
    /// Return the reward to this wallet.
    Refund { job_id: String },
}

/// Terms the buyer sets. Everything else in the signed offer is fixed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Terms {
    pub arbiter: String,
    pub title: String,
    pub details: String,
    pub reward_usdc: String,
    pub deadline: u64,
    pub nonce: String,
}

/// Field order matters: the job id is the hash of this object as compact JSON.
#[derive(Serialize)]
struct Offer<'a> {
    protocol: &'static str,
    network: &'static str,
    program: String,
    buyer: String,
    arbiter: String,
    title: &'a str,
    details: &'a str,
    deadline: u64,
    nonce: &'a str,
    mint: String,
    treasury: String,
    gross_usdc: String,
    worker_usdc: String,
    fee_usdc: String,
    fee_bps: u16,
}

/// Fixed six decimals, as in the published offer.
fn usdc(atomic: u64) -> String {
    format!("{}.{:06}", atomic / 1_000_000, atomic % 1_000_000)
}

pub fn parse_wallet(text: &str, role: &str) -> anyhow::Result<Pubkey> {
    let key = Pubkey::from_str(text.trim())
        .map_err(|_| anyhow::anyhow!("{role} '{text}' is not a Solana address"))?;
    if !key.is_on_curve() || key == Pubkey::default() {
        return Err(anyhow::anyhow!("{role} {key} is not a wallet address"));
    }
    Ok(key)
}

pub fn parse_digest(text: &str, name: &str) -> anyhow::Result<[u8; 32]> {
    let valid = text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !valid {
        return Err(anyhow::anyhow!(
            "{name} must be 64 lowercase hex characters"
        ));
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(text, &mut out)?;
    Ok(out)
}

pub struct Offered {
    pub job_id: [u8; 32],
    pub amount: u64,
    pub arbiter: Pubkey,
}

impl Terms {
    /// Validate the terms and derive the job id exactly as the marketplace does.
    pub fn offer(&self, buyer: &Pubkey) -> anyhow::Result<Offered> {
        let arbiter = parse_wallet(&self.arbiter, "arbiter")?;
        if arbiter == *buyer || arbiter == TREASURY || *buyer == TREASURY {
            return Err(anyhow::anyhow!(
                "the arbiter must differ from the buyer and the marketplace treasury"
            ));
        }
        // The marketplace trims these fields; other bytes would give another job id.
        for (name, text, min, max) in [
            ("title", &self.title, 3, 100),
            ("details", &self.details, 5, 1500),
        ] {
            let edge = |c: char| c.is_whitespace() || c == '\u{feff}';
            let units = text.encode_utf16().count();
            if text.starts_with(edge) || text.ends_with(edge) || units < min || units > max {
                return Err(anyhow::anyhow!(
                    "{name} must be {min}-{max} characters without surrounding spaces"
                ));
            }
        }
        if self.nonce.len() != 32
            || !self
                .nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(anyhow::anyhow!(
                "nonce must be 16 random bytes in lowercase hex"
            ));
        }
        let amount = parse_units(&self.reward_usdc, 6)?;
        if amount == 0 || amount % 50 != 0 {
            return Err(anyhow::anyhow!(
                "reward_usdc must be a positive multiple of 0.000050"
            ));
        }
        let fee = amount / 50;
        let offer = Offer {
            protocol: "manus.job.v1",
            network: "solana:mainnet",
            program: PROGRAM.to_string(),
            buyer: buyer.to_string(),
            arbiter: arbiter.to_string(),
            title: &self.title,
            details: &self.details,
            deadline: self.deadline,
            nonce: &self.nonce,
            mint: USDC.to_string(),
            treasury: TREASURY.to_string(),
            gross_usdc: usdc(amount),
            worker_usdc: usdc(amount - fee),
            fee_usdc: usdc(fee),
            fee_bps: 200,
        };
        Ok(Offered {
            job_id: Sha256::digest(serde_json::to_string(&offer)?).into(),
            amount,
            arbiter,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Open,
    Assigned,
    Submitted,
    Disputed,
    Paid,
    Refunded,
}

/// The on-chain receipt of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub status: Status,
    pub buyer: Pubkey,
    pub job_id: [u8; 32],
    pub worker: Pubkey,
    pub result: [u8; 32],
    pub amount: u64,
    pub deadline: u64,
    pub arbiter: Pubkey,
}

impl Receipt {
    fn parse(data: &[u8]) -> anyhow::Result<Self> {
        if data.len() != RECEIPT_LEN {
            return Err(anyhow::anyhow!("invalid job receipt"));
        }
        let array = |at: usize| -> [u8; 32] { data[at..at + 32].try_into().expect("32 bytes") };
        let number = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().expect("8 bytes"));
        let status = match data[0] {
            1 => Status::Open,
            2 => Status::Assigned,
            // 7 is a submitted result whose review has a time limit. The deadline field then
            // holds the end of the review, which matters only for assigned jobs here.
            3 | 7 => Status::Submitted,
            // 8 is a dispute in which the arbiter has a time limit.
            4 | 8 => Status::Disputed,
            5 => Status::Paid,
            6 => Status::Refunded,
            other => return Err(anyhow::anyhow!("unknown job status {other}")),
        };
        Ok(Self {
            status,
            buyer: Pubkey::from(array(1)),
            job_id: array(33),
            worker: Pubkey::from(array(65)),
            result: array(97),
            amount: number(129),
            deadline: number(137),
            arbiter: Pubkey::from(array(145)),
        })
    }
}

pub fn receipt_address(buyer: &Pubkey, job_id: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[b"job", buyer.as_ref(), job_id], &PROGRAM).0
}

/// What the engine signs, shows to the human and checks against simulation.
#[derive(Debug)]
pub struct Plan {
    pub job_id: [u8; 32],
    pub instructions: Vec<Instruction>,
    pub summary: String,
    pub moves: Moves,
    /// Escrow account when funding, the worker when assigning or paying.
    pub counterparty: Option<Pubkey>,
    /// The full reward of the job, in USDC base units.
    pub amount: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moves {
    /// Exactly this much USDC leaves the wallet.
    Out(u64),
    /// No USDC leaves the wallet.
    Nothing,
    /// At least this much USDC comes back.
    Back(u64),
}

fn instruction(
    op: u8,
    payload: &[u8],
    mut accounts: Vec<AccountMeta>,
    head: [Pubkey; 2],
) -> Instruction {
    let mut all = vec![
        AccountMeta::new(head[0], true),
        AccountMeta::new(head[1], false),
    ];
    all.append(&mut accounts);
    let mut data = vec![op];
    data.extend_from_slice(payload);
    Instruction {
        program_id: PROGRAM,
        accounts: all,
        data,
    }
}

fn create_ata(payer: &Pubkey, owner: &Pubkey) -> Instruction {
    create_associated_token_account_idempotent(payer, owner, &USDC, &spl_token::id())
}

fn fund_instructions(buyer: &Pubkey, offered: &Offered, deadline: u64) -> Vec<Instruction> {
    let state = receipt_address(buyer, &offered.job_id);
    let mut payload = offered.job_id.to_vec();
    payload.extend_from_slice(&offered.amount.to_le_bytes());
    payload.extend_from_slice(&deadline.to_le_bytes());
    payload.extend_from_slice(offered.arbiter.as_ref());
    let accounts = vec![
        AccountMeta::new(get_associated_token_address(&state, &USDC), false),
        AccountMeta::new_readonly(USDC, false),
        AccountMeta::new(get_associated_token_address(buyer, &USDC), false),
        AccountMeta::new_readonly(spl_token::id(), false),
        AccountMeta::new_readonly(solana_system_interface::program::id(), false),
    ];
    vec![
        create_ata(buyer, &state),
        instruction(0, &payload, accounts, [*buyer, state]),
    ]
}

fn settle_instructions(receipt: &Receipt, pay: bool) -> Vec<Instruction> {
    let buyer = receipt.buyer;
    let state = receipt_address(&buyer, &receipt.job_id);
    let mut out = vec![create_ata(&buyer, &buyer)];
    let mut accounts = vec![
        AccountMeta::new(get_associated_token_address(&state, &USDC), false),
        AccountMeta::new_readonly(USDC, false),
        AccountMeta::new(buyer, false),
        AccountMeta::new(get_associated_token_address(&buyer, &USDC), false),
        AccountMeta::new_readonly(spl_token::id(), false),
    ];
    if pay {
        for owner in [receipt.worker, TREASURY] {
            out.push(create_ata(&buyer, &owner));
            accounts.push(AccountMeta::new(
                get_associated_token_address(&owner, &USDC),
                false,
            ));
        }
    }
    let op = if pay { 3 } else { 4 };
    out.push(instruction(op, &receipt.result, accounts, [buyer, state]));
    out
}

/// Decide what `action` does given the receipt currently on chain, if any.
pub fn plan(
    action: &EscrowAction,
    buyer: &Pubkey,
    receipt: Option<&Receipt>,
    now: u64,
) -> anyhow::Result<Plan> {
    let job_id = action.job_id(buyer)?;
    let id = &hex::encode(job_id)[..8];
    if let EscrowAction::Fund(terms) = action {
        if receipt.is_some() {
            return Err(anyhow::anyhow!(
                "job {id} is already funded; nothing was sent"
            ));
        }
        if terms.deadline <= now || terms.deadline - now > MAX_DEADLINE_SECS {
            return Err(anyhow::anyhow!("deadline must be within the next 30 days"));
        }
        let offered = terms.offer(buyer)?;
        let title: String = terms
            .title
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(30)
            .collect();
        return Ok(Plan {
            job_id,
            instructions: fund_instructions(buyer, &offered, terms.deadline),
            summary: format!(
                "Lock {} USDC in escrow job {id}, arbiter {}: {title}",
                format_units(offered.amount, 6),
                offered.arbiter
            ),
            moves: Moves::Out(offered.amount),
            counterparty: Some(receipt_address(buyer, &job_id)),
            amount: offered.amount,
        });
    }

    let receipt = receipt.ok_or_else(|| anyhow::anyhow!("job {id} is not on chain"))?;
    if receipt.buyer != *buyer || receipt.job_id != job_id {
        return Err(anyhow::anyhow!("job {id} belongs to another buyer"));
    }
    let amount = format_units(receipt.amount, 6);
    match action {
        EscrowAction::Fund(_) => unreachable!("handled above"),
        EscrowAction::Assign { worker, .. } => {
            let worker = parse_wallet(worker, "worker")?;
            if receipt.status != Status::Open || now >= receipt.deadline {
                return Err(anyhow::anyhow!("job {id} is no longer open"));
            }
            if [*buyer, receipt.arbiter, TREASURY].contains(&worker) {
                return Err(anyhow::anyhow!(
                    "the worker cannot be the buyer, the arbiter or the treasury"
                ));
            }
            let state = receipt_address(buyer, &job_id);
            Ok(Plan {
                job_id,
                instructions: vec![instruction(1, worker.as_ref(), vec![], [*buyer, state])],
                summary: format!("Assign escrow job {id} ({amount} USDC) to {worker}"),
                moves: Moves::Nothing,
                counterparty: Some(worker),
                amount: receipt.amount,
            })
        }
        EscrowAction::Approve { result_hash, .. } => {
            if !matches!(receipt.status, Status::Submitted | Status::Disputed) {
                return Err(anyhow::anyhow!("job {id} has no result to approve"));
            }
            if parse_digest(result_hash, "result_hash")? != receipt.result {
                return Err(anyhow::anyhow!(
                    "result_hash differs from the submitted result; check the work again"
                ));
            }
            let fee = receipt.amount / 50;
            Ok(Plan {
                job_id,
                instructions: settle_instructions(receipt, true),
                summary: format!(
                    "Pay escrow job {id}: {} USDC to {}, fee {} USDC",
                    format_units(receipt.amount - fee, 6),
                    receipt.worker,
                    format_units(fee, 6)
                ),
                moves: Moves::Nothing,
                counterparty: Some(receipt.worker),
                amount: receipt.amount,
            })
        }
        EscrowAction::Refund { .. } => {
            let allowed = receipt.status == Status::Open
                || (receipt.status == Status::Assigned && now > receipt.deadline);
            if !allowed {
                return Err(anyhow::anyhow!(
                    "job {id} cannot be refunded now: only before assignment, or after the deadline without a result"
                ));
            }
            Ok(Plan {
                job_id,
                instructions: settle_instructions(receipt, false),
                summary: format!("Refund escrow job {id}: {amount} USDC back to this wallet"),
                moves: Moves::Back(receipt.amount),
                counterparty: None,
                amount: receipt.amount,
            })
        }
    }
}

impl EscrowAction {
    pub fn job_id(&self, buyer: &Pubkey) -> anyhow::Result<[u8; 32]> {
        match self {
            EscrowAction::Fund(terms) => Ok(terms.offer(buyer)?.job_id),
            EscrowAction::Assign { job_id, .. }
            | EscrowAction::Approve { job_id, .. }
            | EscrowAction::Refund { job_id } => parse_digest(job_id, "job_id"),
        }
    }
}

/// The program can be upgraded, so compare the deployed bytes with the reviewed build.
fn check_build(program: Option<&Account>, data: Option<&Account>) -> anyhow::Result<()> {
    let matches = match (program, data) {
        (Some(program), Some(data)) => {
            let data_address = Pubkey::find_program_address(&[PROGRAM.as_ref()], &LOADER).0;
            program.owner == LOADER
                && program.executable
                && data.owner == LOADER
                && program.data.len() == 36
                && program.data[..4] == [2, 0, 0, 0]
                && program.data[4..] == *data_address.as_ref()
                && data.data.len() > 45
                && data.data[..4] == [3, 0, 0, 0]
                && BUILDS.contains(&hex::encode(Sha256::digest(&data.data[45..])).as_str())
        }
        _ => false,
    };
    if matches {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "the escrow program on chain is not the reviewed build; refusing to sign"
        ))
    }
}

/// Check the program and read the job's receipt.
pub async fn load(
    rpc: &RpcClient,
    buyer: &Pubkey,
    job_id: &[u8; 32],
) -> anyhow::Result<Option<Receipt>> {
    let data_address = Pubkey::find_program_address(&[PROGRAM.as_ref()], &LOADER).0;
    let keys = [PROGRAM, data_address, receipt_address(buyer, job_id)];
    let accounts = rpc
        .get_multiple_accounts_with_commitment(&keys, CommitmentConfig::confirmed())
        .await?
        .value;
    let get = |at: usize| accounts.get(at).and_then(Option::as_ref);
    check_build(get(0), get(1))?;
    match get(2) {
        Some(account) if account.owner == PROGRAM => Receipt::parse(&account.data).map(Some),
        // Lamports sent to the address in advance do not make it a job.
        _ => Ok(None),
    }
}

/// The public text a worker signs to apply. It is a JSON array, never a transaction.
pub fn application_message(
    job_id: &str,
    worker: &Pubkey,
    proposal: &str,
) -> anyhow::Result<String> {
    parse_digest(job_id, "job_id")?;
    let edge = |c: char| c.is_whitespace() || c == '\u{feff}';
    let units = proposal.encode_utf16().count();
    if units == 0 || units > 600 || proposal.starts_with(edge) || proposal.ends_with(edge) {
        return Err(anyhow::anyhow!(
            "proposal must be 1-600 characters without surrounding spaces"
        ));
    }
    Ok(serde_json::to_string(&(
        "manus.apply.v1",
        PROGRAM.to_string(),
        job_id,
        worker.to_string(),
        proposal,
    ))?)
}

/// Accept only the two texts of the private job chat: a login of this wallet for at most a day, or
/// one message that says exactly `text`. Both are JSON arrays, so they cannot be a transaction.
pub fn check_chat_message(
    message: &str,
    wallet: &Pubkey,
    job_id: &str,
    text: Option<&str>,
    now: u64,
) -> anyhow::Result<()> {
    parse_digest(job_id, "job_id")?;
    let wallet = wallet.to_string();
    let program = PROGRAM.to_string();
    let fields: Vec<serde_json::Value> = serde_json::from_str(message).unwrap_or_default();
    let is = |index: usize, value: &str| fields.get(index).and_then(|f| f.as_str()) == Some(value);
    let common = is(1, &program) && is(2, job_id) && is(3, &wallet);
    // Rebuilding the text refuses any other spelling of the same values.
    let exact = common && serde_json::to_string(&fields)? == message;
    let valid = match text {
        None => {
            fields.len() == 6
                && is(0, "manus.chat.login.v1")
                && is(4, &wallet)
                && fields[5]
                    .as_u64()
                    .is_some_and(|until| until > now && until <= now + 86_400 + 300)
        }
        Some(text) => {
            fields.len() == 7
                && is(0, "manus.chat.v1")
                && fields[4]
                    .as_str()
                    .is_some_and(|previous| parse_digest(previous, "prev").is_ok())
                && fields[5].as_u64().is_some_and(|at| at.abs_diff(now) <= 300)
                && is(6, text)
        }
    };
    if exact && valid {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "this is not the chat text of this job and wallet; refusing to sign"
        ))
    }
}

/// Accept only a message that records `result` for a job, paid for by someone else.
/// Returns the receipt account it writes to.
pub fn check_result_message(
    bytes: &[u8],
    worker: &Pubkey,
    result: &[u8; 32],
) -> anyhow::Result<Pubkey> {
    let refused =
        || anyhow::anyhow!("this message does more than submit the given result; refusing to sign");
    let message: VersionedMessage = bincode::deserialize(bytes).map_err(|_| refused())?;
    if bincode::serialize(&message)? != bytes {
        return Err(refused());
    }
    let VersionedMessage::V0(message) = message else {
        return Err(refused());
    };
    let keys = &message.account_keys;
    let [instruction] = message.instructions.as_slice() else {
        return Err(refused());
    };
    let key = |index: u8| keys.get(index as usize);
    let mut expected = vec![2u8];
    expected.extend_from_slice(result);
    let [actor, receipt] = instruction.accounts.as_slice() else {
        return Err(refused());
    };
    let exact = message.address_table_lookups.is_empty()
        && message.header.num_required_signatures == 2
        && message.header.num_readonly_signed_accounts == 0
        && message.header.num_readonly_unsigned_accounts == 1
        && keys.len() == 4
        && keys[0] != *worker
        && key(instruction.program_id_index) == Some(&PROGRAM)
        && key(*actor) == Some(worker)
        && *actor == 1
        && *receipt == 2
        && instruction.program_id_index == 3
        && instruction.data == expected;
    match key(*receipt) {
        Some(receipt) if exact => Ok(*receipt),
        _ => Err(refused()),
    }
}

/// Check on chain that `receipt` is an assigned job of this worker with the given id.
pub async fn load_assigned(
    rpc: &RpcClient,
    address: &Pubkey,
    worker: &Pubkey,
    job_id: &[u8; 32],
    now: u64,
) -> anyhow::Result<Receipt> {
    let account = rpc
        .get_account_with_commitment(address, CommitmentConfig::confirmed())
        .await?
        .value
        .filter(|account| account.owner == PROGRAM)
        .ok_or_else(|| anyhow::anyhow!("the job is not on chain"))?;
    let buyer = Receipt::parse(&account.data)?.buyer;
    if receipt_address(&buyer, job_id) != *address {
        return Err(anyhow::anyhow!("the message belongs to another job"));
    }
    // Reads again together with the program build.
    let receipt = load(rpc, &buyer, job_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the job is not on chain"))?;
    if receipt.status != Status::Assigned || receipt.worker != *worker || now > receipt.deadline {
        return Err(anyhow::anyhow!(
            "this job is not assigned to this wallet, or its deadline has passed"
        ));
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    // Generated by the marketplace's own transaction builder.
    fn vectors() -> Value {
        serde_json::from_str(include_str!("../tests/escrow_vectors.json")).unwrap()
    }

    fn key(value: &Value) -> Pubkey {
        Pubkey::from_str(value.as_str().unwrap()).unwrap()
    }

    fn terms(value: &Value) -> Terms {
        serde_json::from_value(value.clone()).unwrap()
    }

    fn receipt(v: &Value, status: Status) -> Receipt {
        let terms = terms(&v["terms"]);
        let offered = terms.offer(&key(&v["buyer"])).unwrap();
        let mut result = [0; 32];
        hex::decode_to_slice(v["result_hash"].as_str().unwrap(), &mut result).unwrap();
        Receipt {
            status,
            buyer: key(&v["buyer"]),
            job_id: offered.job_id,
            worker: key(&v["worker"]),
            result,
            amount: offered.amount,
            deadline: terms.deadline,
            arbiter: offered.arbiter,
        }
    }

    fn assert_same(actual: &[Instruction], expected: &Value) {
        let expected = expected.as_array().unwrap();
        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected) {
            assert_eq!(a.program_id, key(&e["program"]));
            assert_eq!(hex::encode(&a.data), e["data"].as_str().unwrap());
            let accounts: Vec<Value> = a
                .accounts
                .iter()
                .map(|m| {
                    let role = u8::from(m.is_writable) + 2 * u8::from(m.is_signer);
                    serde_json::json!([m.pubkey.to_string(), role])
                })
                .collect();
            assert_eq!(Value::Array(accounts), e["accounts"]);
        }
    }

    #[test]
    fn job_ids_match_the_marketplace() {
        let v = vectors();
        let buyer = key(&v["buyer"]);
        for (input, id) in [("terms", "job_id"), ("weird", "weird_job_id")] {
            let offered = terms(&v[input]).offer(&buyer).unwrap();
            assert_eq!(hex::encode(offered.job_id), v[id].as_str().unwrap());
        }
        let offered = terms(&v["terms"]).offer(&buyer).unwrap();
        assert_eq!(receipt_address(&buyer, &offered.job_id), key(&v["state"]));
    }

    #[test]
    fn instructions_match_the_marketplace() {
        let v = vectors();
        let buyer = key(&v["buyer"]);
        let terms = terms(&v["terms"]);
        let job_id = v["job_id"].as_str().unwrap().to_string();
        let now = terms.deadline - 60;

        let fund = plan(&EscrowAction::Fund(terms.clone()), &buyer, None, now).unwrap();
        assert_same(&fund.instructions, &v["ops"]["fund"]);
        assert_eq!(fund.moves, Moves::Out(500_000));
        assert!(fund.summary.contains(&terms.arbiter));

        let assign = EscrowAction::Assign {
            job_id: job_id.clone(),
            worker: v["worker"].as_str().unwrap().into(),
        };
        let assign = plan(&assign, &buyer, Some(&receipt(&v, Status::Open)), now).unwrap();
        assert_same(&assign.instructions, &v["ops"]["assign"]);

        let approve = EscrowAction::Approve {
            job_id: job_id.clone(),
            result_hash: v["result_hash"].as_str().unwrap().into(),
        };
        let approve = plan(&approve, &buyer, Some(&receipt(&v, Status::Submitted)), now).unwrap();
        assert_same(&approve.instructions, &v["ops"]["approve"]);
        assert!(approve.summary.contains("0.49 USDC"));
        assert!(approve.summary.contains("fee 0.01 USDC"));

        // The vector carries a result hash, so the refund is of an expired assignment.
        let refund = EscrowAction::Refund { job_id };
        let late = terms.deadline + 1;
        let refund = plan(&refund, &buyer, Some(&receipt(&v, Status::Assigned)), late).unwrap();
        assert_same(&refund.instructions, &v["ops"]["refund"]);
        assert_eq!(refund.moves, Moves::Back(500_000));
    }

    #[test]
    fn unsafe_or_late_actions_are_refused() {
        let v = vectors();
        let buyer = key(&v["buyer"]);
        let good = terms(&v["terms"]);
        let now = good.deadline - 60;
        let job_id = v["job_id"].as_str().unwrap().to_string();

        for change in [
            (|t: &mut Terms| t.arbiter = TREASURY.to_string()) as fn(&mut Terms),
            |t| t.arbiter = Pubkey::default().to_string(),
            |t| t.title = " padded".into(),
            |t| t.nonce = "AB".repeat(16),
            |t| t.reward_usdc = "0.000051".into(),
            |t| t.reward_usdc = "0".into(),
            |t| t.deadline += 31 * 86_400,
            |t| t.deadline -= 120,
        ] {
            let mut bad = good.clone();
            change(&mut bad);
            assert!(
                plan(&EscrowAction::Fund(bad.clone()), &buyer, None, now).is_err(),
                "{bad:?}"
            );
        }
        let own_arbiter = Terms {
            arbiter: buyer.to_string(),
            ..good.clone()
        };
        assert!(plan(&EscrowAction::Fund(own_arbiter), &buyer, None, now).is_err());
        let open = receipt(&v, Status::Open);
        assert!(plan(&EscrowAction::Fund(good), &buyer, Some(&open), now).is_err());

        let assign = |worker: Pubkey| EscrowAction::Assign {
            job_id: job_id.clone(),
            worker: worker.to_string(),
        };
        assert!(plan(&assign(open.arbiter), &buyer, Some(&open), now).is_err());
        assert!(plan(&assign(buyer), &buyer, Some(&open), now).is_err());
        let assigned = receipt(&v, Status::Assigned);
        assert!(plan(&assign(open.worker), &buyer, Some(&assigned), now).is_err());
        assert!(plan(
            &assign(open.worker),
            &Pubkey::new_unique(),
            Some(&open),
            now
        )
        .is_err());

        let submitted = receipt(&v, Status::Submitted);
        let wrong = EscrowAction::Approve {
            job_id: job_id.clone(),
            result_hash: "00".repeat(32),
        };
        assert!(plan(&wrong, &buyer, Some(&submitted), now).is_err());
        let refund = EscrowAction::Refund { job_id };
        assert!(plan(&refund, &buyer, Some(&assigned), now).is_err());
        assert!(plan(&refund, &buyer, Some(&submitted), now + 1_000).is_err());
        assert!(plan(&refund, &buyer, None, now).is_err());
    }

    #[test]
    fn chat_signatures_cover_only_this_wallet_job_and_text() {
        let wallet = Pubkey::new_unique();
        let (job, now) = ("ab".repeat(32), 1_800_000_000u64);
        let login = |until: u64, key: &Pubkey| {
            format!(r#"["manus.chat.login.v1","{PROGRAM}","{job}","{wallet}","{key}",{until}]"#)
        };
        let check = |message: &str, text| check_chat_message(message, &wallet, &job, text, now);
        assert!(check(&login(now + 86_400, &wallet), None).is_ok());
        assert!(check(&login(now + 90_000, &wallet), None).is_err());
        assert!(check(&login(now, &wallet), None).is_err());
        assert!(check(&login(now + 60, &Pubkey::new_unique()), None).is_err());
        assert!(check(&login(now + 60, &wallet), Some("Hi")).is_err());

        // JSON.stringify leaves non-ASCII text as it is and escapes only quotes and controls.
        let text = "Привет, \"done\"\n\u{2028}🙂";
        let previous = "0".repeat(64);
        let body = format!(
            "[\"manus.chat.v1\",\"{PROGRAM}\",\"{job}\",\"{wallet}\",\"{previous}\",{now},\"Привет, \\\"done\\\"\\n\u{2028}🙂\"]"
        );
        assert!(check(&body, Some(text)).is_ok());
        assert!(check(&body, Some("Something else")).is_err());
        assert!(check(&body, None).is_err());
        assert!(check(&body.replace("\",\"", "\", \""), Some(text)).is_err());
        let stranger = Pubkey::new_unique();
        assert!(check_chat_message(&body, &stranger, &job, Some(text), now).is_err());
        assert!(check_chat_message(&body, &wallet, &"cd".repeat(32), Some(text), now).is_err());
        assert!(check_chat_message(&body, &wallet, &job, Some(text), now + 301).is_err());
        for other in ["", "[]", "{}", "manus.chat.v1", r#"["manus.apply.v1"]"#] {
            assert!(check(other, None).is_err());
            assert!(check(other, Some("")).is_err());
        }
    }

    #[test]
    fn a_worker_signs_only_the_exact_application_and_result() {
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        let v = vectors();
        let (worker, m) = (key(&v["worker"]), &v["messages"]);
        let job_id = v["job_id"].as_str().unwrap();
        let proposal = m["proposal"].as_str().unwrap();
        assert_eq!(
            application_message(job_id, &worker, proposal).unwrap(),
            m["application"].as_str().unwrap()
        );
        assert!(application_message(job_id, &worker, " padded").is_err());
        assert!(application_message(job_id, &worker, "").is_err());
        assert!(application_message("abc", &worker, "Ready").is_err());

        let bytes = |name: &str| B64.decode(m[name].as_str().unwrap()).unwrap();
        let mut result = [0u8; 32];
        hex::decode_to_slice(v["result_hash"].as_str().unwrap(), &mut result).unwrap();
        let good = bytes("result");
        assert_eq!(
            check_result_message(&good, &worker, &result).unwrap(),
            key(&v["state"])
        );
        // Another result, another wallet, a fee paid by the worker, another action, two actions.
        assert!(check_result_message(&good, &worker, &[1; 32]).is_err());
        assert!(check_result_message(&good, &key(&v["buyer"]), &result).is_err());
        for name in ["self_paid", "approve", "twice"] {
            assert!(
                check_result_message(&bytes(name), &worker, &result).is_err(),
                "{name}"
            );
        }
        // No single changed byte may pass, except in the fee payer, blockhash or receipt keys,
        // which cannot spend anything and are checked on chain.
        let mut accepted = vec![];
        for at in 0..good.len() {
            let mut changed = good.clone();
            changed[at] ^= 1;
            if check_result_message(&changed, &worker, &result).is_ok() {
                accepted.push(at);
            }
        }
        assert!(accepted.len() <= 96, "{accepted:?}");
        let mut longer = good.clone();
        longer.push(0);
        assert!(check_result_message(&longer, &worker, &result).is_err());
    }

    #[test]
    fn another_program_build_is_refused() {
        let data_address = Pubkey::find_program_address(&[PROGRAM.as_ref()], &LOADER).0;
        let mut pointer = vec![2, 0, 0, 0];
        pointer.extend_from_slice(data_address.as_ref());
        let account = |data: Vec<u8>, executable| Account {
            lamports: 1,
            data,
            owner: LOADER,
            executable,
            rent_epoch: 0,
        };
        let mut upgraded = vec![3, 0, 0, 0];
        upgraded.resize(200, 7);
        let program = account(pointer, true);
        assert!(check_build(Some(&program), Some(&account(upgraded, false))).is_err());
        assert!(check_build(Some(&program), None).is_err());
    }

    #[test]
    fn receipts_parse_by_layout() {
        let v = vectors();
        let expected = receipt(&v, Status::Submitted);
        let mut data = vec![3];
        data.extend_from_slice(expected.buyer.as_ref());
        data.extend_from_slice(&expected.job_id);
        data.extend_from_slice(expected.worker.as_ref());
        data.extend_from_slice(&expected.result);
        data.extend_from_slice(&expected.amount.to_le_bytes());
        data.extend_from_slice(&expected.deadline.to_le_bytes());
        data.extend_from_slice(expected.arbiter.as_ref());
        assert_eq!(Receipt::parse(&data).unwrap(), expected);
        data[0] = 7;
        assert_eq!(Receipt::parse(&data).unwrap().status, Status::Submitted);
        data[0] = 8;
        assert_eq!(Receipt::parse(&data).unwrap().status, Status::Disputed);
        data[0] = 9;
        assert!(Receipt::parse(&data).is_err());
        data[0] = 0;
        assert!(Receipt::parse(&data).is_err());
        assert!(Receipt::parse(&data[1..]).is_err());
    }
}
