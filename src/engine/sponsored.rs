//! x402 exact SVM. Only the facilitator broadcasts. A lost response is an
//! unknown payment, never permission to create another transaction.
use super::*;
use crate::x402::{self, HttpCall, ResolvedChallenge};
use anyhow::ensure;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use solana_sdk::{
    compute_budget::ComputeBudgetInstruction,
    instruction::Instruction,
    message::{v0, VersionedMessage},
};
use spl_associated_token_account::get_associated_token_address;

fn build(
    payer: Pubkey,
    sponsor: Pubkey,
    recipient: Pubkey,
    mint: Pubkey,
    amount: u64,
    memo: &str,
    hash: Hash,
) -> anyhow::Result<VersionedTransaction> {
    ensure!(
        payer != sponsor && payer != recipient && sponsor != recipient,
        "invalid sponsored roles"
    );
    let instructions = [
        ComputeBudgetInstruction::set_compute_unit_limit(100_000),
        ComputeBudgetInstruction::set_compute_unit_price(1),
        spl_token::instruction::transfer_checked(
            &spl_token::id(),
            &get_associated_token_address(&payer, &mint),
            &mint,
            &get_associated_token_address(&recipient, &mint),
            &payer,
            &[],
            amount,
            6,
        )?,
        Instruction::new_with_bytes(
            Pubkey::from_str("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr")?,
            memo.as_bytes(),
            vec![],
        ),
    ];
    let message = v0::Message::try_compile(&sponsor, &instructions, &[], hash)?;
    ensure!(
        message.header.num_required_signatures == 2
            && message.account_keys[..2] == [sponsor, payer],
        "unexpected signer layout"
    );
    Ok(VersionedTransaction {
        signatures: vec![Signature::default(); 2],
        message: VersionedMessage::V0(message),
    })
}

fn header(r: &ResolvedChallenge, tx: &VersionedTransaction) -> anyhow::Result<String> {
    Ok(B64.encode(serde_json::to_vec(&json!({
        "x402Version": 2, "resource": {"url": r.resource_url}, "accepted": r.accepted,
        "payload": {"transaction": B64.encode(bincode::serialize(tx)?)}
    }))?))
}

// The sponsor's transaction id must be a valid signature over OUR message.
// Never release budget based on a server-provided, unrelated failed transaction.
fn settlement(response: &Value, network: &str, sponsor: &Pubkey, message: &[u8]) -> Option<String> {
    let bytes = B64
        .decode(response["payment_response_header"].as_str()?)
        .ok()?;
    let body: Value = serde_json::from_slice(&bytes).ok()?;
    if body["success"] != true || body["network"] != network {
        return None;
    }
    let id = body["transaction"].as_str()?;
    Signature::from_str(id)
        .ok()?
        .verify(sponsor.as_ref(), message)
        .then(|| id.to_string())
}

impl AgentWallet {
    pub(crate) async fn sponsored_payment(
        &self,
        r: &ResolvedChallenge,
        http: Option<&HttpCall>,
        request_id: Option<String>,
        dry_run: bool,
    ) -> anyhow::Result<Value> {
        let call = http.ok_or_else(|| anyhow::anyhow!("sponsored x402 requires a URL"))?;
        let mut url = reqwest::Url::parse(&call.url)?;
        ensure!(
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none(),
            "expected HTTPS resource"
        );
        let full = url.clone();
        url.set_query(None);
        ensure!(
            r.resource_url == full.as_str() || r.resource_url == url.as_str(),
            "x402 resource mismatch"
        );
        let mint = match (self.cluster.as_str(), r.network.as_str()) {
            ("mainnet-beta", x402::SOLANA_MAINNET_CAIP2) => crate::mints::USDC_MINT,
            ("devnet", x402::SOLANA_DEVNET_CAIP2) => crate::budget::DEVNET_USDC_MINT,
            _ => anyhow::bail!("unsupported sponsored network"),
        };
        ensure!(
            r.accepted.asset == mint && r.amount_atomic <= i64::MAX as u64,
            "expected canonical USDC and bounded amount"
        );
        let extra = r
            .accepted
            .extra
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing fee payer"))?;
        let sponsor = Pubkey::from_str(extra["feePayer"].as_str().unwrap_or_default())?;
        ensure!(extra.get("splits").is_none(), "split payments unsupported");
        let key = request_id.ok_or_else(|| anyhow::anyhow!("stable request_id required"))?;
        validate_request_id(&key)?;
        let params = json!({"url":call.url,"terms":r.accepted,"payer":self.address().to_string()});
        let digest = hex::encode(Sha256::digest(serde_json::to_vec(&json!([
            params,
            call.method,
            call.body,
            call.headers
        ]))?));
        let guard = self.spend_lock.lock().await;
        let lock = self.store.lock_spending().await?;
        if let Some((old, record)) = self.store.find_by_request(&key).await? {
            ensure!(old == digest, "request_id conflict");
            return Ok(json!({"idempotent_replay":true, "operation":view(&record)}));
        }
        let memo = match extra.get("memo") {
            None => uuid::Uuid::new_v4().simple().to_string(),
            Some(Value::String(m))
                if !m.is_empty() && m.len() <= 64 && m.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                m.clone()
            }
            _ => anyhow::bail!("unsupported x402 memo"),
        };
        let hash = self.rpc.get_latest_blockhash().await?;
        let mut transaction = build(
            self.address(),
            sponsor,
            r.payee,
            Pubkey::from_str(mint)?,
            r.amount_atomic,
            &memo,
            hash,
        )?;
        let asset = tx::resolve_asset(&self.rpc, mint, &self.cluster).await?;
        let effects =
            tx::simulate_effects(&self.rpc, &transaction, &self.address(), &[&asset], false)
                .await?;
        ensure!(
            effects.sol_before == effects.sol_after,
            "unexpected SOL movement"
        );
        let exposure = measure(
            &Shape::SendToken {
                to: r.payee,
                mint: mint.into(),
                amount: r.amount_atomic,
            },
            &effects,
            0,
        )?;
        let budget = self.budget().await?;
        let decision = merge(
            decide(&budget, &self.store.spent_last_day(None).await?, &exposure),
            &["sponsored API payment".into()],
        );
        let summary = format!(
            "{} USDC → {} on {}. Sponsor {}. {}",
            format_units(r.amount_atomic, 6),
            r.payee,
            self.cluster,
            sponsor,
            r.domain
        );
        if dry_run {
            return Ok(
                json!({"dry_run":true,"summary":summary,"decision":decision,"simulation":effects_view(&effects),"exposure":exposure_view(&exposure)}),
            );
        }
        if let Decision::Deny { reason } = &decision {
            anyhow::bail!("{reason}");
        }
        let id = format!("op_{}", uuid::Uuid::new_v4().simple());
        self.store
            .insert(&id, Some(&key), &digest, "x402", &summary, &params)
            .await?;
        self.store
            .set_evaluation(&id, &summary, &exposure, &serde_json::to_value(&decision)?)
            .await?;
        self.store
            .set_status(&id, "awaiting_approval", None, None, None)
            .await?;
        drop(lock);
        drop(guard);
        let approver = self.approver.clone();
        let outcome = {
            let _prompt = self.approval_lock.lock().await;
            tokio::task::spawn_blocking(move || approver.request(&summary)).await?
        };
        match outcome {
            ApprovalOutcome::Approved { method } => self.store.set_approval(&id, &method).await?,
            ApprovalOutcome::Denied { reason } => {
                self.store
                    .set_status(&id, "denied", None, None, Some(&reason))
                    .await?;
                return self.result(&id).await;
            }
        }
        let guard = self.spend_lock.lock().await;
        let lock = self.store.lock_spending().await?;
        if self.budget().await? != budget
            || !self
                .rpc
                .is_blockhash_valid(&hash, CommitmentConfig::confirmed())
                .await?
            || self
                .store
                .get(&id)
                .await?
                .is_none_or(|op| op.status != "awaiting_approval")
        {
            return self.fail(&id, "approval stale or budget changed").await;
        }
        let message = transaction.message.serialize();
        transaction.signatures[1] = self.signer.try_sign_message(&message)?;
        let proof = header(r, &transaction)?;
        self.store
            .set_status(
                &id,
                "submission_unknown",
                None,
                None,
                Some("awaiting verified sponsor signature"),
            )
            .await?;
        drop(lock);
        drop(guard);
        let response = x402::retry_with_payment_header(call, &proof).await.ok();
        if let Some(sig) = response
            .as_ref()
            .and_then(|res| settlement(res, &r.network, &sponsor, &message))
        {
            self.store
                .set_status(&id, "submitted", Some(&sig), None, None)
                .await?;
            let _ = self.refresh(&id).await;
        }
        self.report(&id).await;
        let mut result = self.result(&id).await?;
        result["manus_receipt"] =
            x402::build_receipt(r, "USDC", 6, &self.cluster, &self.address(), &memo, &result);
        result["http_response"] = json!(response);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sponsored_wire_and_rejection() {
        let payer = Pubkey::new_unique();
        let sponsor = Pubkey::new_unique();
        let payee = Pubkey::new_unique();
        let mint = Pubkey::from_str(crate::budget::DEVNET_USDC_MINT).unwrap();
        let tx = build(
            payer,
            sponsor,
            payee,
            mint,
            5000,
            "fixture",
            Hash::new_unique(),
        )
        .unwrap();
        assert_eq!(tx.signatures, vec![Signature::default(); 2]);
        assert!(build(
            payer,
            payer,
            payee,
            mint,
            5000,
            "fixture",
            Hash::new_unique()
        )
        .is_err());
        let challenge = json!({"x402Version":2,"resource":{"url":"https://example.org/data"},
            "accepts":[{"scheme":"exact","amount":"5000","asset":mint.to_string(),
            "network":x402::SOLANA_DEVNET_CAIP2,"payTo":payee.to_string(),"maxTimeoutSeconds":60,
            "extra":{"feePayer":sponsor.to_string()}}]});
        let r =
            x402::resolve_challenge(&serde_json::from_value(challenge).unwrap(), "devnet").unwrap();
        let proof = header(&r, &tx).unwrap();
        let payload: Value = serde_json::from_slice(&B64.decode(&proof).unwrap()).unwrap();
        let bytes = B64
            .decode(payload["payload"]["transaction"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            bincode::deserialize::<VersionedTransaction>(&bytes).unwrap(),
            tx
        );
        let forged = json!({"success":true,"network":r.network,"transaction":Signature::default().to_string()});
        assert!(settlement(
            &json!({"payment_response_header":B64.encode(forged.to_string())}),
            &r.network,
            &sponsor,
            &tx.message.serialize()
        )
        .is_none());
        if std::env::var_os("MANUS_PRINT_UNSIGNED_FIXTURE").is_some() {
            println!("UNSIGNED={proof}");
        }
    }
}
