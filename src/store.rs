//! Durable local record of every agent wallet operation and the active budget.

use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
use sqlx::Row;
use std::path::PathBuf;
use std::str::FromStr;

use super::budget::{Budget, Category, Exposure, SpentToday};

/// Statuses that may already have moved funds and therefore count against the budget.
const COMMITTED_STATUSES: &str =
    "'submitting','submitted','submission_unknown','processed','confirmed','finalized'";

/// An operation waiting for the human reserves its amount, so other calls cannot
/// spend the same allowance meanwhile. Reservations older than this were interrupted.
const APPROVAL_RESERVATION_MINUTES: i64 = 10;

#[derive(Debug, Clone)]
pub struct InvoiceRecord {
    pub invoice_id: String,
    pub role: String,
    pub document_json: String,
    pub status: String,
    pub payment_signature: Option<String>,
    pub operation_id: Option<String>,
    pub attempts: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeRecord {
    pub operation_id: String,
    pub kind: String,
    pub input_mint: String,
    pub input_symbol: String,
    pub input_amount: u64,
    pub input_decimals: u8,
    pub output_mint: String,
    pub output_symbol: String,
    pub output_amount: u64,
    pub output_decimals: u8,
    pub sol_value_lamports: u64,
    #[serde(default)]
    pub tag: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriggerRecord {
    pub id: String,
    pub from_token: String,
    pub to_token: String,
    pub amount: String,
    pub slippage_bps: u16,
    pub take_profit_rate: Option<f64>,
    pub stop_loss_rate: Option<f64>,
    #[serde(default)]
    pub trailing_stop_bps: Option<u16>,
    #[serde(default)]
    pub peak_rate: Option<f64>,
    #[serde(default)]
    pub tag: Option<String>,
    pub status: String,
    pub triggered_reason: Option<String>,
    pub operation_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationRecord {
    pub id: String,
    pub request_id: Option<String>,
    pub kind: String,
    pub status: String,
    pub summary: String,
    pub params: serde_json::Value,
    pub exposure: Option<Exposure>,
    pub decision: Option<serde_json::Value>,
    pub approval: Option<String>,
    pub signature: Option<String>,
    pub slot: Option<i64>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    spending_lock_path: PathBuf,
}

/// An OS lock shared by every process using this wallet database. Closing the
/// file releases it, including when a process exits unexpectedly.
pub struct SpendingLock {
    _file: std::fs::File,
}

impl Store {
    pub async fn open(path: &std::path::Path) -> anyhow::Result<Self> {
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let spending_lock_path = std::fs::canonicalize(path)?.with_extension("spend.lock");
        let store = Self {
            pool,
            spending_lock_path,
        };
        store.migrate().await?;
        Ok(store)
    }

    pub async fn lock_spending(&self) -> anyhow::Result<SpendingLock> {
        let path = self.spending_lock_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options.open(path)?;
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            #[cfg(not(unix))]
            return Err(anyhow::anyhow!("spending lock requires Unix file locking"));
            Ok::<_, anyhow::Error>(SpendingLock { _file: file })
        })
        .await?
    }

    async fn migrate(&self) -> anyhow::Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS agent_operations (
                id TEXT PRIMARY KEY,
                request_id TEXT UNIQUE,
                request_hash TEXT,
                kind TEXT NOT NULL,
                status TEXT NOT NULL,
                summary TEXT NOT NULL,
                params_json TEXT NOT NULL,
                exposure_json TEXT,
                category TEXT,
                sol_out INTEGER NOT NULL DEFAULT 0,
                token_mint TEXT,
                token_out INTEGER NOT NULL DEFAULT 0,
                decision_json TEXT,
                approval TEXT,
                signature TEXT,
                blockhash TEXT,
                slot INTEGER,
                error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS agent_operations_created ON agent_operations(created_at)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS agent_budget (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                budget_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS agent_invoices (
                invoice_id TEXT PRIMARY KEY,
                role TEXT NOT NULL,
                document_json TEXT NOT NULL,
                status TEXT NOT NULL,
                payment_signature TEXT,
                operation_id TEXT,
                attempts INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS agent_trades (
                operation_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                input_mint TEXT NOT NULL,
                input_symbol TEXT NOT NULL,
                input_amount INTEGER NOT NULL,
                input_decimals INTEGER NOT NULL,
                output_mint TEXT NOT NULL,
                output_symbol TEXT NOT NULL,
                output_amount INTEGER NOT NULL,
                output_decimals INTEGER NOT NULL,
                sol_value_lamports INTEGER NOT NULL,
                tag TEXT,
                created_at TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        let _ = sqlx::query("ALTER TABLE agent_trades ADD COLUMN tag TEXT")
            .execute(&self.pool)
            .await;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS agent_triggers (
                id TEXT PRIMARY KEY,
                from_token TEXT NOT NULL,
                to_token TEXT NOT NULL,
                amount TEXT NOT NULL,
                slippage_bps INTEGER NOT NULL,
                take_profit_rate REAL,
                stop_loss_rate REAL,
                trailing_stop_bps INTEGER,
                peak_rate REAL,
                tag TEXT,
                status TEXT NOT NULL,
                triggered_reason TEXT,
                operation_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        let _ = sqlx::query("ALTER TABLE agent_triggers ADD COLUMN trailing_stop_bps INTEGER")
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("ALTER TABLE agent_triggers ADD COLUMN peak_rate REAL")
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("ALTER TABLE agent_triggers ADD COLUMN tag TEXT")
            .execute(&self.pool)
            .await;
        // Older versions treated an expired blockhash plus an absent RPC status
        // as proof of non-landing. That is ambiguous if transaction history was
        // unavailable, so retain the signature and make retries conservative.
        sqlx::query(
            "UPDATE agent_operations SET status = 'submission_unknown',
                error = 'legacy blockhash expiry did not prove non-landing', updated_at = ?
             WHERE status = 'expired' AND signature IS NOT NULL",
        )
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn budget(&self) -> anyhow::Result<Option<Budget>> {
        let row = sqlx::query("SELECT budget_json FROM agent_budget WHERE id = 1")
            .fetch_optional(&self.pool)
            .await?;
        row.map(|row| Ok(serde_json::from_str(&row.get::<String, _>("budget_json"))?))
            .transpose()
    }

    pub async fn save_budget(&self, budget: &Budget) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO agent_budget (id, budget_json, updated_at) VALUES (1, ?, ?)
             ON CONFLICT(id) DO UPDATE SET budget_json = excluded.budget_json, updated_at = excluded.updated_at",
        )
        .bind(serde_json::to_string(budget)?)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Existing operation for an idempotency key, or None when the key is new.
    pub async fn find_by_request(
        &self,
        request_id: &str,
    ) -> anyhow::Result<Option<(String, OperationRecord)>> {
        let row = sqlx::query("SELECT * FROM agent_operations WHERE request_id = ?")
            .bind(request_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| {
            (
                row.get::<Option<String>, _>("request_hash")
                    .unwrap_or_default(),
                record_from_row(&row),
            )
        }))
    }

    pub async fn insert(
        &self,
        id: &str,
        request_id: Option<&str>,
        request_hash: &str,
        kind: &str,
        summary: &str,
        params: &serde_json::Value,
    ) -> anyhow::Result<()> {
        let now = now();
        sqlx::query(
            "INSERT INTO agent_operations
                (id, request_id, request_hash, kind, status, summary, params_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, 'prepared', ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(request_id)
        .bind(request_hash)
        .bind(kind)
        .bind(summary)
        .bind(params.to_string())
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_evaluation(
        &self,
        id: &str,
        summary: &str,
        exposure: &Exposure,
        decision: &serde_json::Value,
    ) -> anyhow::Result<()> {
        let (token_mint, token_out) = match &exposure.token_out {
            Some((mint, amount)) => (Some(mint.clone()), *amount as i64),
            None => (None, 0),
        };
        sqlx::query(
            "UPDATE agent_operations SET summary = ?, exposure_json = ?, category = ?, sol_out = ?,
                token_mint = ?, token_out = ?, decision_json = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(summary)
        .bind(serde_json::to_string(exposure)?)
        .bind(category_name(exposure.category))
        .bind(exposure.sol_out as i64)
        .bind(token_mint)
        .bind(token_out)
        .bind(decision.to_string())
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_status(
        &self,
        id: &str,
        status: &str,
        signature: Option<&str>,
        slot: Option<i64>,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE agent_operations SET status = ?, signature = COALESCE(?, signature),
                slot = COALESCE(?, slot), error = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(status)
        .bind(signature)
        .bind(slot)
        .bind(error)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Advance an on-chain status atomically. Concurrent RPC responses may arrive
    /// out of order, including a late send response after a status refresh.
    pub async fn advance_chain_status(
        &self,
        id: &str,
        status: &str,
        slot: Option<i64>,
        error: Option<&str>,
    ) -> anyhow::Result<String> {
        let rank = match status {
            "submitted" => 1,
            "submission_unknown" => 2,
            "processed" => 3,
            "confirmed" => 4,
            "finalized" | "failed" | "expired" => 5,
            _ => return Err(anyhow::anyhow!("invalid on-chain status '{status}'")),
        };
        sqlx::query(
            "UPDATE agent_operations SET status = ?, slot = COALESCE(?, slot),
                error = ?, updated_at = ?
             WHERE id = ? AND status IN
                ('submitting','submission_unknown','submitted','processed','confirmed')
               AND CASE status
                    WHEN 'submitting' THEN 0
                    WHEN 'submitted' THEN 1
                    WHEN 'submission_unknown' THEN 2
                    WHEN 'processed' THEN 3
                    WHEN 'confirmed' THEN 4
                    ELSE 5 END < ?",
        )
        .bind(status)
        .bind(slot)
        .bind(error)
        .bind(now())
        .bind(id)
        .bind(rank)
        .execute(&self.pool)
        .await?;
        self.get(id)
            .await?
            .map(|record| record.status)
            .ok_or_else(|| anyhow::anyhow!("unknown operation {id}"))
    }

    /// Record the signature and blockhash durably before the bytes are broadcast.
    pub async fn set_submitting(
        &self,
        id: &str,
        signature: &str,
        blockhash: &str,
    ) -> anyhow::Result<()> {
        let result = sqlx::query(
            "UPDATE agent_operations SET status = 'submitting', signature = ?, blockhash = ?,
                error = NULL, updated_at = ?
             WHERE id = ? AND status IN ('prepared', 'awaiting_approval')",
        )
        .bind(signature)
        .bind(blockhash)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(anyhow::anyhow!("operation {id} is no longer reservable"));
        }
        Ok(())
    }

    pub async fn blockhash(&self, id: &str) -> anyhow::Result<Option<String>> {
        let row = sqlx::query("SELECT blockhash FROM agent_operations WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.and_then(|row| row.get::<Option<String>, _>("blockhash")))
    }

    /// Whether an operation already owns this transaction signature.
    pub async fn signature_in_use(
        &self,
        signature: &str,
        except_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let row =
            sqlx::query("SELECT 1 FROM agent_operations WHERE signature = ? AND id != ? LIMIT 1")
                .bind(signature)
                .bind(except_id.unwrap_or(""))
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.is_some())
    }

    pub async fn set_approval(&self, id: &str, approval: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE agent_operations SET approval = ?, updated_at = ? WHERE id = ?")
            .bind(approval)
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get(&self, id: &str) -> anyhow::Result<Option<OperationRecord>> {
        let row = sqlx::query("SELECT * FROM agent_operations WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(record_from_row))
    }

    pub async fn recent(&self, limit: i64) -> anyhow::Result<Vec<OperationRecord>> {
        let rows = sqlx::query("SELECT * FROM agent_operations ORDER BY created_at DESC LIMIT ?")
            .bind(limit.clamp(1, 200))
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(record_from_row).collect())
    }

    /// Operations whose on-chain outcome is not yet final.
    pub async fn unsettled(&self) -> anyhow::Result<Vec<OperationRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM agent_operations
             WHERE status IN ('submitting','submitted','submission_unknown','processed','confirmed')
               AND signature IS NOT NULL
             ORDER BY updated_at ASC LIMIT 50",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(record_from_row).collect())
    }

    /// Rotate the bounded reconciliation batch even when an RPC lookup fails.
    pub async fn mark_reconciled(&self, id: &str) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE agent_operations SET updated_at = ? WHERE id = ?
             AND status IN ('submitting','submitted','submission_unknown','processed','confirmed')",
        )
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Close reservations whose approval wait was interrupted (crash, restart).
    pub async fn expire_stale_approvals(&self) -> anyhow::Result<u64> {
        let cutoff = (chrono::Utc::now() - chrono::Duration::minutes(APPROVAL_RESERVATION_MINUTES))
            .to_rfc3339();
        let result = sqlx::query(
            "UPDATE agent_operations SET status = 'denied', error = 'approval was interrupted',
                updated_at = ?
             WHERE status = 'awaiting_approval' AND updated_at < ?",
        )
        .bind(now())
        .bind(cutoff)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Committed and reserved amounts in the trailing 24 hours, excluding `except_id`.
    pub async fn spent_last_day(&self, except_id: Option<&str>) -> anyhow::Result<SpentToday> {
        self.expire_stale_approvals().await?;
        let since = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
        let rows = sqlx::query(&format!(
            "SELECT category, sol_out, token_mint, token_out FROM agent_operations
             WHERE created_at >= ? AND id != ?
               AND (status IN ({COMMITTED_STATUSES}) OR status = 'awaiting_approval')"
        ))
        .bind(since)
        .bind(except_id.unwrap_or(""))
        .fetch_all(&self.pool)
        .await?;
        let mut spent = SpentToday::default();
        for row in rows {
            let sol_out = row.get::<i64, _>("sol_out").max(0) as u64;
            match row.get::<Option<String>, _>("category").as_deref() {
                Some("convert") => spent.convert_sol = spent.convert_sol.saturating_add(sol_out),
                _ => spent.send_sol = spent.send_sol.saturating_add(sol_out),
            }
            if let Some(mint) = row.get::<Option<String>, _>("token_mint") {
                let amount = row.get::<i64, _>("token_out").max(0) as u64;
                let entry = spent.send_tokens.entry(mint).or_insert(0);
                *entry = entry.saturating_add(amount);
            }
        }
        Ok(spent)
    }

    /// USDC base units locked in marketplace jobs in the trailing 24 hours, including jobs that were
    /// refunded since. Unsettled operations count.
    pub async fn hired_last_day(&self) -> anyhow::Result<u64> {
        self.expire_stale_approvals().await?;
        let since = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
        let total: i64 = sqlx::query_scalar(&format!(
            "SELECT COALESCE(SUM(token_out), 0) FROM agent_operations
             WHERE kind = 'escrow' AND created_at >= ?
               AND (status IN ({COMMITTED_STATUSES}) OR status = 'awaiting_approval')"
        ))
        .bind(since)
        .fetch_one(&self.pool)
        .await?;
        Ok(total.max(0) as u64)
    }

    /// Seconds elapsed since the most recent committed or pending conversion operation.
    pub async fn last_conversion_age_secs(
        &self,
        except_id: Option<&str>,
    ) -> anyhow::Result<Option<u64>> {
        self.expire_stale_approvals().await?;
        let row = sqlx::query(&format!(
            "SELECT created_at FROM agent_operations
             WHERE category = 'convert' AND id != ?
               AND (status IN ({COMMITTED_STATUSES}) OR status = 'awaiting_approval')
             ORDER BY created_at DESC LIMIT 1"
        ))
        .bind(except_id.unwrap_or(""))
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let created_at: String = row.get("created_at");
        let parsed = chrono::DateTime::parse_from_rfc3339(&created_at)
            .map(|dt| dt.with_timezone(&chrono::Utc))?;
        let elapsed = (chrono::Utc::now() - parsed).num_seconds().max(0) as u64;
        Ok(Some(elapsed))
    }

    pub async fn record_trade(&self, trade: &TradeRecord) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO agent_trades
                (operation_id, kind, input_mint, input_symbol, input_amount, input_decimals,
                 output_mint, output_symbol, output_amount, output_decimals, sol_value_lamports, tag, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(operation_id) DO UPDATE SET
                input_amount = excluded.input_amount,
                output_amount = excluded.output_amount,
                sol_value_lamports = excluded.sol_value_lamports,
                tag = COALESCE(excluded.tag, agent_trades.tag)",
        )
        .bind(&trade.operation_id)
        .bind(&trade.kind)
        .bind(&trade.input_mint)
        .bind(&trade.input_symbol)
        .bind(trade.input_amount as i64)
        .bind(trade.input_decimals as i64)
        .bind(&trade.output_mint)
        .bind(&trade.output_symbol)
        .bind(trade.output_amount as i64)
        .bind(trade.output_decimals as i64)
        .bind(trade.sol_value_lamports as i64)
        .bind(&trade.tag)
        .bind(&trade.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Chronological list of committed conversions for portfolio cost-basis and PnL tracking.
    pub async fn committed_trades(&self) -> anyhow::Result<Vec<TradeRecord>> {
        let rows = sqlx::query(&format!(
            "SELECT t.* FROM agent_trades t
             INNER JOIN agent_operations o ON o.id = t.operation_id
             WHERE o.status IN ({COMMITTED_STATUSES})
             ORDER BY t.created_at ASC"
        ))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| TradeRecord {
                operation_id: row.get("operation_id"),
                kind: row.get("kind"),
                input_mint: row.get("input_mint"),
                input_symbol: row.get("input_symbol"),
                input_amount: row.get::<i64, _>("input_amount").max(0) as u64,
                input_decimals: row.get::<i64, _>("input_decimals").clamp(0, 18) as u8,
                output_mint: row.get("output_mint"),
                output_symbol: row.get("output_symbol"),
                output_amount: row.get::<i64, _>("output_amount").max(0) as u64,
                output_decimals: row.get::<i64, _>("output_decimals").clamp(0, 18) as u8,
                sol_value_lamports: row.get::<i64, _>("sol_value_lamports").max(0) as u64,
                tag: row.try_get("tag").ok().flatten(),
                created_at: row.get("created_at"),
            })
            .collect())
    }

    pub async fn put_trigger(&self, trigger: &TriggerRecord) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO agent_triggers
                (id, from_token, to_token, amount, slippage_bps, take_profit_rate, stop_loss_rate,
                 trailing_stop_bps, peak_rate, tag, status, triggered_reason, operation_id, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&trigger.id)
        .bind(&trigger.from_token)
        .bind(&trigger.to_token)
        .bind(&trigger.amount)
        .bind(trigger.slippage_bps as i64)
        .bind(trigger.take_profit_rate)
        .bind(trigger.stop_loss_rate)
        .bind(trigger.trailing_stop_bps.map(|v| v as i64))
        .bind(trigger.peak_rate)
        .bind(&trigger.tag)
        .bind(&trigger.status)
        .bind(&trigger.triggered_reason)
        .bind(&trigger.operation_id)
        .bind(&trigger.created_at)
        .bind(&trigger.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_trigger_peak(&self, id: &str, peak_rate: f64) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE agent_triggers SET peak_rate = ?, updated_at = ?
             WHERE id = ? AND status = 'active'",
        )
        .bind(peak_rate)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_triggers(&self, active_only: bool) -> anyhow::Result<Vec<TriggerRecord>> {
        let query = if active_only {
            "SELECT * FROM agent_triggers WHERE status = 'active' ORDER BY created_at ASC"
        } else {
            "SELECT * FROM agent_triggers ORDER BY created_at DESC LIMIT 100"
        };
        let rows = sqlx::query(query).fetch_all(&self.pool).await?;
        Ok(rows.iter().map(trigger_from_row).collect())
    }

    pub async fn cancel_trigger(&self, id: &str) -> anyhow::Result<Option<TriggerRecord>> {
        sqlx::query(
            "UPDATE agent_triggers SET status = 'cancelled', updated_at = ?
             WHERE id = ? AND status = 'active'",
        )
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query("SELECT * FROM agent_triggers WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(trigger_from_row))
    }

    /// Atomically claim an active trigger so two background watchers never fire the same OCO bracket twice.
    pub async fn claim_trigger(&self, id: &str, reason: &str) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE agent_triggers SET status = 'executing', triggered_reason = ?, updated_at = ?
             WHERE id = ? AND status = 'active'",
        )
        .bind(reason)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn finish_trigger(
        &self,
        id: &str,
        status: &str,
        operation_id: Option<&str>,
        reason: Option<&str>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE agent_triggers SET status = ?, operation_id = COALESCE(?, operation_id),
                triggered_reason = COALESCE(?, triggered_reason), updated_at = ?
             WHERE id = ?",
        )
        .bind(status)
        .bind(operation_id)
        .bind(reason)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn put_invoice(
        &self,
        invoice_id: &str,
        role: &str,
        document_json: &str,
    ) -> anyhow::Result<()> {
        if let Some(existing) = self.invoice(invoice_id).await? {
            if existing.document_json != document_json {
                return Err(anyhow::anyhow!(
                    "invoice_id '{invoice_id}' already belongs to a different bill"
                ));
            }
            return Ok(());
        }
        let now = now();
        sqlx::query(
            "INSERT INTO agent_invoices
                (invoice_id, role, document_json, status, attempts, created_at, updated_at)
             VALUES (?, ?, ?, 'open', 0, ?, ?)",
        )
        .bind(invoice_id)
        .bind(role)
        .bind(document_json)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn invoice(&self, invoice_id: &str) -> anyhow::Result<Option<InvoiceRecord>> {
        let row = sqlx::query("SELECT * FROM agent_invoices WHERE invoice_id = ?")
            .bind(invoice_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(invoice_from_row))
    }

    pub async fn update_invoice(
        &self,
        invoice_id: &str,
        status: &str,
        payment_signature: Option<&str>,
        operation_id: Option<&str>,
        attempts: Option<i64>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE agent_invoices SET status = ?,
                payment_signature = COALESCE(?, payment_signature),
                operation_id = COALESCE(?, operation_id),
                attempts = COALESCE(?, attempts),
                updated_at = ?
             WHERE invoice_id = ?",
        )
        .bind(status)
        .bind(payment_signature)
        .bind(operation_id)
        .bind(attempts)
        .bind(now())
        .bind(invoice_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

fn invoice_from_row(row: &sqlx::sqlite::SqliteRow) -> InvoiceRecord {
    InvoiceRecord {
        invoice_id: row.get("invoice_id"),
        role: row.get("role"),
        document_json: row.get("document_json"),
        status: row.get("status"),
        payment_signature: row.get("payment_signature"),
        operation_id: row.get("operation_id"),
        attempts: row.get("attempts"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn trigger_from_row(row: &sqlx::sqlite::SqliteRow) -> TriggerRecord {
    TriggerRecord {
        id: row.get("id"),
        from_token: row.get("from_token"),
        to_token: row.get("to_token"),
        amount: row.get("amount"),
        slippage_bps: row.get::<i64, _>("slippage_bps").clamp(1, 10_000) as u16,
        take_profit_rate: row.get("take_profit_rate"),
        stop_loss_rate: row.get("stop_loss_rate"),
        trailing_stop_bps: row
            .try_get::<Option<i64>, _>("trailing_stop_bps")
            .ok()
            .flatten()
            .map(|v| v.clamp(1, 9_999) as u16),
        peak_rate: row.try_get("peak_rate").ok().flatten(),
        tag: row.try_get("tag").ok().flatten(),
        status: row.get("status"),
        triggered_reason: row.get("triggered_reason"),
        operation_id: row.get("operation_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn category_name(category: Category) -> &'static str {
    match category {
        Category::Send => "send",
        Category::Convert => "convert",
    }
}

fn record_from_row(row: &sqlx::sqlite::SqliteRow) -> OperationRecord {
    fn parse<T: serde::de::DeserializeOwned>(
        row: &sqlx::sqlite::SqliteRow,
        column: &str,
    ) -> Option<T> {
        row.get::<Option<String>, _>(column)
            .and_then(|text| serde_json::from_str(&text).ok())
    }
    OperationRecord {
        id: row.get("id"),
        request_id: row.get("request_id"),
        kind: row.get("kind"),
        status: row.get("status"),
        summary: row.get("summary"),
        params: parse(row, "params_json").unwrap_or(serde_json::Value::Null),
        exposure: parse(row, "exposure_json"),
        decision: parse(row, "decision_json"),
        approval: row.get("approval"),
        signature: row.get("signature"),
        slot: row.get("slot"),
        error: row.get("error"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spending_lock_child_process() {
        let Ok(path) = std::env::var("MANUS_AGENT_LOCK_TEST_DB") else {
            return;
        };
        let path = PathBuf::from(path);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = Store::open(&path).await.unwrap();
            std::fs::write(path.with_extension("ready"), b"ready").unwrap();
            let _guard = store.lock_spending().await.unwrap();
            std::fs::write(path.with_extension("acquired"), b"acquired").unwrap();
        });
    }

    #[tokio::test]
    async fn spending_lock_blocks_another_process() {
        let (store, path) = temp_store().await;
        let guard = store.lock_spending().await.unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::tests::spending_lock_child_process"])
            .env("MANUS_AGENT_LOCK_TEST_DB", &path)
            .spawn()
            .unwrap();
        let ready = path.with_extension("ready");
        let acquired = path.with_extension("acquired");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !ready.exists() {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "child exited before ready"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child did not open the shared wallet database");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !acquired.exists(),
            "child acquired a lock held by this process"
        );
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while child.try_wait().unwrap().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child did not finish after lock release");
        assert!(child.wait().unwrap().success());
        assert!(acquired.exists(), "child never acquired the released lock");
        for file in [ready, acquired, path.with_extension("spend.lock"), path] {
            let _ = std::fs::remove_file(file);
        }
    }

    #[tokio::test]
    async fn spending_lock_serializes_independent_store_instances() {
        let (first, path) = temp_store().await;
        let second = Store::open(&path).await.unwrap();
        let guard = first.lock_spending().await.unwrap();
        let blocked = tokio::spawn(async move { second.lock_spending().await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !blocked.is_finished(),
            "a second store acquired the spending lock"
        );
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(2), blocked)
            .await
            .expect("the lock was not released")
            .unwrap();
        let _ = std::fs::remove_file(path.with_extension("spend.lock"));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn chain_status_never_moves_backward() {
        let (store, path) = temp_store().await;
        store
            .insert("op", None, "hash", "send", "send", &serde_json::json!({}))
            .await
            .unwrap();
        store
            .set_submitting("op", "signature", "blockhash")
            .await
            .unwrap();
        assert_eq!(
            store
                .advance_chain_status("op", "submission_unknown", None, None)
                .await
                .unwrap(),
            "submission_unknown"
        );
        assert_eq!(
            store
                .advance_chain_status("op", "submitted", None, None)
                .await
                .unwrap(),
            "submission_unknown"
        );
        assert_eq!(
            store
                .advance_chain_status("op", "processed", Some(10), None)
                .await
                .unwrap(),
            "processed"
        );
        assert_eq!(
            store
                .advance_chain_status("op", "submitted", None, None)
                .await
                .unwrap(),
            "processed"
        );
        assert_eq!(
            store
                .advance_chain_status("op", "finalized", Some(12), None)
                .await
                .unwrap(),
            "finalized"
        );
        assert_eq!(
            store
                .advance_chain_status("op", "confirmed", Some(11), None)
                .await
                .unwrap(),
            "finalized"
        );
        assert_eq!(
            store
                .advance_chain_status("op", "failed", None, Some("late error"))
                .await
                .unwrap(),
            "finalized"
        );
        let record = store.get("op").await.unwrap().unwrap();
        assert_eq!(record.slot, Some(12));
        assert_eq!(record.error, None);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn legacy_expired_submission_is_unknown_after_reopen() {
        let (store, path) = temp_store().await;
        store
            .insert("old", None, "hash", "send", "send", &serde_json::json!({}))
            .await
            .unwrap();
        store
            .set_submitting("old", "signature", "blockhash")
            .await
            .unwrap();
        store
            .set_status("old", "expired", None, None, None)
            .await
            .unwrap();
        drop(store);
        let reopened = Store::open(&path).await.unwrap();
        assert_eq!(
            reopened.get("old").await.unwrap().unwrap().status,
            "submission_unknown"
        );
        let _ = std::fs::remove_file(path);
    }

    async fn temp_store() -> (Store, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("manus-agent-{}.db", uuid::Uuid::new_v4()));
        (Store::open(&path).await.unwrap(), path)
    }

    #[tokio::test]
    async fn hired_today_counts_committed_and_waiting_jobs_only() {
        let (store, path) = temp_store().await;
        let decision = serde_json::json!({"decision": "auto"});
        for (id, kind, status, amount) in [
            ("a", "escrow", "finalized", Some(500_000)),
            ("b", "escrow", "failed", Some(100)),
            ("c", "escrow", "submission_unknown", Some(20)),
            ("d", "escrow", "awaiting_approval", Some(3)),
            ("e", "escrow", "denied", Some(100)),
            ("f", "escrow", "finalized", None),
            ("g", "send", "finalized", Some(100)),
        ] {
            let exposure = Exposure {
                category: Category::Send,
                sol_out: 0,
                fees: 5_000,
                token_out: amount.map(|units| ("Usdc".to_string(), units)),
                recipient: None,
            };
            store
                .insert(id, None, "h", kind, "s", &serde_json::json!({}))
                .await
                .unwrap();
            store
                .set_evaluation(id, "s", &exposure, &decision)
                .await
                .unwrap();
            store
                .set_status(id, status, None, None, None)
                .await
                .unwrap();
        }
        assert_eq!(store.hired_last_day().await.unwrap(), 500_023);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn only_committed_operations_count_against_budget() {
        let (store, path) = temp_store().await;
        let exposure = Exposure {
            category: Category::Send,
            sol_out: 700,
            fees: 5_000,
            token_out: Some(("Mint".into(), 5)),
            recipient: None,
        };
        let decision = serde_json::json!({"decision": "auto"});
        for (id, status) in [
            ("a", "finalized"),
            ("b", "failed"),
            ("c", "submission_unknown"),
        ] {
            store
                .insert(id, None, "h", "send", "s", &serde_json::json!({}))
                .await
                .unwrap();
            store
                .set_evaluation(id, "s", &exposure, &decision)
                .await
                .unwrap();
            store
                .set_status(id, status, None, None, None)
                .await
                .unwrap();
        }
        let spent = store.spent_last_day(None).await.unwrap();
        assert_eq!(spent.send_sol, 1_400);
        assert_eq!(spent.send_tokens.get("Mint"), Some(&10));
        let spent = store.spent_last_day(Some("a")).await.unwrap();
        assert_eq!(spent.send_sol, 700);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn pending_approvals_reserve_until_interrupted() {
        let (store, path) = temp_store().await;
        let exposure = Exposure {
            category: Category::Send,
            sol_out: 900,
            fees: 5_000,
            token_out: None,
            recipient: None,
        };
        store
            .insert("wait", None, "h", "send", "s", &serde_json::json!({}))
            .await
            .unwrap();
        store
            .set_evaluation("wait", "s", &exposure, &serde_json::json!({}))
            .await
            .unwrap();
        store
            .set_status("wait", "awaiting_approval", None, None, None)
            .await
            .unwrap();
        assert_eq!(store.spent_last_day(None).await.unwrap().send_sol, 900);

        // Pretend the wait began long ago, as after a crash.
        sqlx::query("UPDATE agent_operations SET updated_at = '2000-01-01T00:00:00+00:00'")
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(store.spent_last_day(None).await.unwrap().send_sol, 0);
        assert_eq!(store.get("wait").await.unwrap().unwrap().status, "denied");
        assert!(store
            .set_submitting("wait", "signature", "blockhash")
            .await
            .is_err());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn budget_round_trips() {
        let (store, path) = temp_store().await;
        assert!(store.budget().await.unwrap().is_none());
        let budget = Budget::default_for_cluster("devnet");
        store.save_budget(&budget).await.unwrap();
        assert_eq!(store.budget().await.unwrap(), Some(budget));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn an_invoice_keeps_its_bill() {
        let (store, path) = temp_store().await;
        store
            .put_invoice("inv_1", "issued", "{\"invoice\":1}")
            .await
            .unwrap();
        store
            .put_invoice("inv_1", "issued", "{\"invoice\":1}")
            .await
            .unwrap();
        assert!(store
            .put_invoice("inv_1", "issued", "{\"invoice\":2}")
            .await
            .is_err());
        store
            .update_invoice("inv_1", "paid", Some("sig"), Some("op_1"), Some(1))
            .await
            .unwrap();
        let row = store.invoice("inv_1").await.unwrap().unwrap();
        assert_eq!(row.status, "paid");
        assert_eq!(row.payment_signature.as_deref(), Some("sig"));
        assert_eq!(row.attempts, 1);
        let _ = std::fs::remove_file(path);
    }
}
