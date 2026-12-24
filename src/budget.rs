//! Spending budget for an agent-operated hot wallet.
//!
//! The budget is the primary blast-radius control: inside it an agent acts on its
//! own, outside it a human must approve with a platform presence check. Budgets
//! are stored locally and can only be *raised* through that same approval gate.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const LAMPORTS_PER_SOL: u64 = 1_000_000_000;

/// Per-operation and rolling-day ceilings in base units.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Limits {
    pub per_op: u64,
    pub daily: u64,
}

impl Limits {
    fn covers(&self, other: &Limits) -> bool {
        self.per_op >= other.per_op && self.daily >= other.daily
    }
}

/// What an operation does to value held by the wallet.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Value leaves the wallet for another owner (send, pay).
    Send,
    /// Value stays in the wallet but changes form (swap, stake, unstake).
    Convert,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Budget {
    /// SOL outflow limits for transfers to other owners, in lamports.
    pub send_sol: Limits,
    /// SOL-denominated limits for swaps and liquid staking, in lamports.
    pub convert_sol: Limits,
    /// Per-mint limits for SPL token transfers, in the mint's base units.
    #[serde(default)]
    pub send_tokens: BTreeMap<String, Limits>,
    /// Recipients that never need approval inside the limits above.
    #[serde(default)]
    pub trusted_recipients: Vec<String>,
    /// When true, any recipient outside `trusted_recipients` needs approval.
    #[serde(default)]
    pub require_trusted_recipients: bool,
    /// Largest slippage an agent may request for conversions.
    pub max_slippage_bps: u16,
    /// Tokens (mint addresses or canonical symbols) allowed for swaps without approval when `require_allowed_tokens` is true.
    #[serde(default)]
    pub allowed_tokens: Vec<String>,
    /// When true, swapping into any token outside `allowed_tokens` requires approval.
    #[serde(default)]
    pub require_allowed_tokens: bool,
    /// Minimum seconds between committed conversions before the next swap executes without approval.
    #[serde(default)]
    pub swap_cooldown_secs: u64,
    /// Daily realized-loss circuit breaker in lamports (0 = disabled). When trailing-24h realized loss
    /// exceeds this threshold, new non-exit conversions require human approval.
    #[serde(default)]
    pub max_daily_loss_sol: u64,
    /// USDC the agent may lock in marketplace jobs on its own, in base units. Inside it the agent
    /// also assigns, approves and refunds. `None`: every marketplace step asks the human.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hire_usdc: Option<Limits>,
}

impl Budget {
    /// Conservative mainnet defaults agreed with the operator.
    pub fn default_for_cluster(cluster: &str) -> Self {
        let mut send_tokens = BTreeMap::new();
        let usdc = if cluster == "mainnet-beta" {
            crate::mints::USDC_MINT
        } else {
            DEVNET_USDC_MINT
        };
        send_tokens.insert(
            usdc.to_string(),
            Limits {
                per_op: 25 * 1_000_000,
                daily: 100 * 1_000_000,
            },
        );
        Self {
            send_sol: Limits {
                per_op: LAMPORTS_PER_SOL / 2,
                daily: 2 * LAMPORTS_PER_SOL,
            },
            convert_sol: Limits {
                per_op: LAMPORTS_PER_SOL / 2,
                daily: 2 * LAMPORTS_PER_SOL,
            },
            send_tokens,
            trusted_recipients: Vec::new(),
            require_trusted_recipients: false,
            max_slippage_bps: 100,
            allowed_tokens: Vec::new(),
            require_allowed_tokens: false,
            swap_cooldown_secs: 0,
            max_daily_loss_sol: 0,
            hire_usdc: None,
        }
    }

    /// Nothing may leave the wallet. It can sign marketplace applications, results and chat, and
    /// receive money. For a mainnet wallet on a server whose owner chose `--earn-only`.
    pub fn earn_only() -> Self {
        let nothing = Limits {
            per_op: 0,
            daily: 0,
        };
        Self {
            send_sol: nothing,
            convert_sol: nothing,
            send_tokens: BTreeMap::new(),
            trusted_recipients: Vec::new(),
            require_trusted_recipients: true,
            max_slippage_bps: 0,
            allowed_tokens: Vec::new(),
            require_allowed_tokens: true,
            swap_cooldown_secs: 0,
            max_daily_loss_sol: 0,
            hire_usdc: None,
        }
    }

    /// `earn_only` plus USDC that the owner allows at setup: up to `usdc` for transfers and, counted
    /// separately, up to `usdc` for marketplace jobs. Capped, because no human watches there.
    pub fn unattended(usdc: Limits) -> anyhow::Result<Self> {
        anyhow::ensure!(
            usdc.per_op <= UNATTENDED_USDC.per_op && usdc.daily <= UNATTENDED_USDC.daily,
            "where nobody can approve, the most is {} USDC at a time and {} a day",
            format_units(UNATTENDED_USDC.per_op, 6),
            format_units(UNATTENDED_USDC.daily, 6)
        );
        anyhow::ensure!(
            usdc.per_op <= usdc.daily,
            "the daily limit is below the limit per payment"
        );
        let mut budget = Self::earn_only();
        budget.require_trusted_recipients = false;
        budget
            .send_tokens
            .insert(crate::mints::USDC_MINT.to_string(), usdc);
        budget.hire_usdc = Some(usdc);
        Ok(budget)
    }

    /// True when `proposed` lets the agent hire for more than this budget does.
    pub fn widens_hiring(&self, proposed: &Budget) -> bool {
        match (&self.hire_usdc, &proposed.hire_usdc) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(current), Some(proposed)) => !current.covers(proposed),
        }
    }

    /// Why a marketplace step for a job of `amount` needs the human. Empty when it does not.
    /// `locks` is true only for funding. The other steps move money that is locked already, so
    /// they count against the size of a job but not against the day.
    pub fn hire_reasons(&self, amount: u64, locks: bool, hired_today: u64) -> Vec<String> {
        let Some(limits) = &self.hire_usdc else {
            return vec!["escrow needs your approval, there is no hiring budget".to_string()];
        };
        let mut reasons = Vec::new();
        if amount > limits.per_op {
            reasons.push(format!(
                "a job of {} USDC is above the hiring limit of {} per job",
                format_units(amount, 6),
                format_units(limits.per_op, 6)
            ));
        }
        let projected = hired_today.saturating_add(amount);
        if locks && projected > limits.daily {
            reasons.push(format!(
                "{} USDC hired today would exceed the hiring limit of {} per day",
                format_units(projected, 6),
                format_units(limits.daily, 6)
            ));
        }
        reasons
    }

    /// True when `proposed` grants no permission this budget does not already grant.
    /// Only a non-widening change may be applied without human approval.
    pub fn permits_without_approval(&self, proposed: &Budget) -> bool {
        let loss_limit_widened = match (self.max_daily_loss_sol, proposed.max_daily_loss_sol) {
            (0, _) => false,
            (_, 0) => true,
            (cur, prop) => prop > cur,
        };
        if !self.send_sol.covers(&proposed.send_sol)
            || !self.convert_sol.covers(&proposed.convert_sol)
            || proposed.max_slippage_bps > self.max_slippage_bps
            || (self.require_trusted_recipients && !proposed.require_trusted_recipients)
            || (self.require_allowed_tokens && !proposed.require_allowed_tokens)
            || proposed.swap_cooldown_secs < self.swap_cooldown_secs
            || loss_limit_widened
            || self.widens_hiring(proposed)
        {
            return false;
        }
        for (mint, limits) in &proposed.send_tokens {
            match self.send_tokens.get(mint) {
                Some(current) if current.covers(limits) => {}
                _ => return false,
            }
        }
        proposed
            .trusted_recipients
            .iter()
            .all(|recipient| self.trusted_recipients.contains(recipient))
            && proposed
                .allowed_tokens
                .iter()
                .all(|token| self.allowed_tokens.contains(token))
    }
}

/// What a mainnet wallet may spend where no human can approve, unless the owner says otherwise.
pub const UNATTENDED_DEFAULT: Limits = Limits {
    per_op: 1_000_000,
    daily: 3 * 1_000_000,
};

/// The most a mainnet wallet may spend on its own where no human can approve.
pub const UNATTENDED_USDC: Limits = Limits {
    per_op: 5 * 1_000_000,
    daily: 20 * 1_000_000,
};

pub const DEVNET_USDC_MINT: &str = "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU";

/// The value an operation moves, measured from simulation rather than from the
/// agent's request, so a request cannot understate what a transaction does.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Exposure {
    pub category: Category,
    /// SOL value leaving the wallet (or converted), excluding fees, in lamports.
    pub sol_out: u64,
    /// Network fees and account rent. Bounded per operation kind by the engine and
    /// reported, but not counted against limits.
    #[serde(default)]
    pub fees: u64,
    /// Net token outflow for SPL transfers: (mint, base units).
    pub token_out: Option<(String, u64)>,
    pub recipient: Option<String>,
}

/// Amounts already committed today by operations that may have landed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpentToday {
    pub send_sol: u64,
    pub convert_sol: u64,
    pub send_tokens: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    Auto,
    NeedsApproval { reasons: Vec<String> },
    Deny { reason: String },
}

pub fn decide(budget: &Budget, spent: &SpentToday, exposure: &Exposure) -> Decision {
    let mut reasons = Vec::new();

    let (limits, spent_sol, label) = match exposure.category {
        Category::Send => (&budget.send_sol, spent.send_sol, "send"),
        Category::Convert => (&budget.convert_sol, spent.convert_sol, "convert"),
    };
    check_limits(
        limits,
        spent_sol,
        exposure.sol_out,
        &format!("{label} SOL"),
        &mut reasons,
    );

    if let Some((mint, amount)) = &exposure.token_out {
        match budget.send_tokens.get(mint) {
            Some(token_limits) => check_limits(
                token_limits,
                spent.send_tokens.get(mint).copied().unwrap_or(0),
                *amount,
                &format!("token {mint}"),
                &mut reasons,
            ),
            None => reasons.push(format!("token {mint} has no agent budget")),
        }
    }

    if let Some(recipient) = &exposure.recipient {
        if budget.require_trusted_recipients
            && !budget.trusted_recipients.iter().any(|r| r == recipient)
        {
            reasons.push(format!("recipient {recipient} is not trusted"));
        }
    }

    if reasons.is_empty() {
        Decision::Auto
    } else {
        Decision::NeedsApproval { reasons }
    }
}

fn check_limits(limits: &Limits, spent: u64, amount: u64, label: &str, reasons: &mut Vec<String>) {
    if amount > limits.per_op {
        reasons.push(format!(
            "{label}: {amount} exceeds per-operation limit {}",
            limits.per_op
        ));
    }
    let projected = spent.saturating_add(amount);
    if projected > limits.daily {
        reasons.push(format!(
            "{label}: {projected} today would exceed daily limit {}",
            limits.daily
        ));
    }
}

/// Parse a decimal amount such as "0.25" into base units without floating point.
pub fn parse_units(text: &str, decimals: u8) -> anyhow::Result<u64> {
    let text = text.trim();
    if text.is_empty() || text.starts_with('-') || text.starts_with('+') {
        return Err(anyhow::anyhow!("amount must be a positive decimal number"));
    }
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if !whole.chars().all(|c| c.is_ascii_digit()) || !fraction.chars().all(|c| c.is_ascii_digit()) {
        return Err(anyhow::anyhow!("amount '{text}' is not a decimal number"));
    }
    if fraction.len() > decimals as usize {
        return Err(anyhow::anyhow!(
            "amount '{text}' has more than {decimals} decimal places"
        ));
    }
    let scale = 10u64
        .checked_pow(decimals as u32)
        .ok_or_else(|| anyhow::anyhow!("unsupported decimals {decimals}"))?;
    let whole: u64 = if whole.is_empty() { 0 } else { whole.parse()? };
    let padded = format!("{fraction:0<width$}", width = decimals as usize);
    let fraction: u64 = if padded.is_empty() {
        0
    } else {
        padded.parse()?
    };
    let units = whole
        .checked_mul(scale)
        .and_then(|value| value.checked_add(fraction))
        .ok_or_else(|| anyhow::anyhow!("amount '{text}' is too large"))?;
    if units == 0 {
        return Err(anyhow::anyhow!("amount must be greater than zero"));
    }
    Ok(units)
}

pub fn format_units(units: u64, decimals: u8) -> String {
    if decimals == 0 {
        return units.to_string();
    }
    let scale = 10u64.pow(decimals as u32);
    let fraction = format!("{:0width$}", units % scale, width = decimals as usize);
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        (units / scale).to_string()
    } else {
        format!("{}.{}", units / scale, fraction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(sol_out: u64) -> Exposure {
        Exposure {
            category: Category::Send,
            sol_out,
            fees: 5_000,
            token_out: None,
            recipient: Some("Recipient1111".into()),
        }
    }

    #[test]
    fn inside_budget_is_automatic() {
        let budget = Budget::default_for_cluster("mainnet-beta");
        let decision = decide(
            &budget,
            &SpentToday::default(),
            &send(LAMPORTS_PER_SOL / 10),
        );
        assert_eq!(decision, Decision::Auto);
    }

    #[test]
    fn a_limit_is_reachable_exactly_despite_fees() {
        let budget = Budget::default_for_cluster("mainnet-beta");
        let decision = decide(
            &budget,
            &SpentToday::default(),
            &send(budget.send_sol.per_op),
        );
        assert_eq!(decision, Decision::Auto);
    }

    #[test]
    fn per_operation_and_daily_limits_need_approval() {
        let budget = Budget::default_for_cluster("mainnet-beta");
        let over_op = decide(&budget, &SpentToday::default(), &send(LAMPORTS_PER_SOL));
        assert!(matches!(over_op, Decision::NeedsApproval { .. }));

        let spent = SpentToday {
            send_sol: 2 * LAMPORTS_PER_SOL - 1,
            ..Default::default()
        };
        let over_day = decide(&budget, &spent, &send(2));
        assert!(matches!(over_day, Decision::NeedsApproval { .. }));
    }

    #[test]
    fn conversions_use_their_own_allowance() {
        let budget = Budget::default_for_cluster("mainnet-beta");
        let spent = SpentToday {
            send_sol: 2 * LAMPORTS_PER_SOL,
            ..Default::default()
        };
        let exposure = Exposure {
            category: Category::Convert,
            sol_out: LAMPORTS_PER_SOL / 4,
            fees: 0,
            token_out: None,
            recipient: None,
        };
        assert_eq!(decide(&budget, &spent, &exposure), Decision::Auto);
    }

    #[test]
    fn unbudgeted_tokens_and_untrusted_recipients_need_approval() {
        let mut budget = Budget::default_for_cluster("mainnet-beta");
        let exposure = Exposure {
            category: Category::Send,
            sol_out: 0,
            fees: 5_000,
            token_out: Some(("UnknownMint".into(), 1)),
            recipient: Some("Stranger".into()),
        };
        assert!(matches!(
            decide(&budget, &SpentToday::default(), &exposure),
            Decision::NeedsApproval { .. }
        ));

        budget.require_trusted_recipients = true;
        let decision = decide(&budget, &SpentToday::default(), &send(1));
        match decision {
            Decision::NeedsApproval { reasons } => {
                assert!(reasons[0].contains("not trusted"))
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn an_earning_wallet_sends_nothing_and_cannot_widen_itself() {
        let budget = Budget::earn_only();
        let spent = SpentToday::default();
        for exposure in [
            send(1),
            Exposure {
                category: Category::Convert,
                ..send(1)
            },
            Exposure {
                token_out: Some((crate::mints::USDC_MINT.into(), 1)),
                ..send(0)
            },
            Exposure {
                recipient: Some("somebody".into()),
                ..send(0)
            },
        ] {
            assert!(
                matches!(
                    decide(&budget, &spent, &exposure),
                    Decision::NeedsApproval { .. }
                ),
                "{exposure:?}"
            );
        }
        assert!(!budget.hire_reasons(1, true, 0).is_empty());
        assert!(!budget.permits_without_approval(&Budget::default_for_cluster("mainnet-beta")));
        let mut one = budget.clone();
        one.send_sol.per_op = 1;
        assert!(!budget.permits_without_approval(&one));
    }

    #[test]
    fn unattended_spending_stays_in_usdc_inside_a_cap() {
        let usdc = |per_op: u64, daily: u64| Limits {
            per_op: per_op * 1_000_000,
            daily: daily * 1_000_000,
        };
        let pay = |amount: u64| Exposure {
            token_out: Some((crate::mints::USDC_MINT.into(), amount * 1_000_000)),
            recipient: Some("somebody".into()),
            ..send(0)
        };
        let budget = Budget::unattended(UNATTENDED_DEFAULT).unwrap();
        let mut spent = SpentToday::default();
        assert_eq!(decide(&budget, &spent, &pay(1)), Decision::Auto);
        assert!(budget.hire_reasons(1_000_000, true, 2_000_000).is_empty());
        for refused in [
            pay(2),
            send(1),
            Exposure {
                category: Category::Convert,
                ..send(1)
            },
        ] {
            assert!(matches!(
                decide(&budget, &spent, &refused),
                Decision::NeedsApproval { .. }
            ));
        }
        spent
            .send_tokens
            .insert(crate::mints::USDC_MINT.into(), 3_000_000);
        assert!(matches!(
            decide(&budget, &spent, &pay(1)),
            Decision::NeedsApproval { .. }
        ));
        assert!(!budget.hire_reasons(1_000_000, true, 3_000_000).is_empty());
        assert!(!budget.permits_without_approval(&Budget::unattended(usdc(2, 3)).unwrap()));
        for wrong in [usdc(6, 20), usdc(5, 21), usdc(3, 1)] {
            assert!(Budget::unattended(wrong).is_err());
        }
    }

    #[test]
    fn widening_a_budget_requires_approval() {
        let current = Budget::default_for_cluster("mainnet-beta");
        let mut tighter = current.clone();
        tighter.send_sol.daily /= 2;
        assert!(current.permits_without_approval(&tighter));

        let mut wider = current.clone();
        wider.send_sol.per_op *= 2;
        assert!(!current.permits_without_approval(&wider));

        let mut new_recipient = current.clone();
        new_recipient.trusted_recipients.push("Someone".into());
        assert!(!current.permits_without_approval(&new_recipient));

        let mut new_token = current.clone();
        new_token.send_tokens.insert(
            "Mint".into(),
            Limits {
                per_op: 1,
                daily: 1,
            },
        );
        assert!(!current.permits_without_approval(&new_token));

        let mut with_cooldown = current.clone();
        with_cooldown.swap_cooldown_secs = 300;
        with_cooldown.require_allowed_tokens = true;
        assert!(current.permits_without_approval(&with_cooldown));
        assert!(!with_cooldown.permits_without_approval(&current));

        let mut with_allowed_mint = with_cooldown.clone();
        with_allowed_mint.allowed_tokens.push("SOL".into());
        assert!(!with_cooldown.permits_without_approval(&with_allowed_mint));
    }

    #[test]
    fn hiring_is_off_until_a_human_sets_a_budget_and_stays_inside_it() {
        let off = Budget::default_for_cluster("mainnet-beta");
        assert_eq!(off.hire_reasons(1, true, 0).len(), 1);
        assert_eq!(off.hire_reasons(1, false, 0).len(), 1);

        let mut on = off.clone();
        on.hire_usdc = Some(Limits {
            per_op: 1_000_000,
            daily: 2_000_000,
        });
        assert!(!off.permits_without_approval(&on));
        assert!(on.permits_without_approval(&off));
        assert!(on.hire_reasons(1_000_000, true, 1_000_000).is_empty());
        assert_eq!(on.hire_reasons(1_000_001, true, 0).len(), 1);
        assert_eq!(on.hire_reasons(1_000_000, true, 1_000_001).len(), 1);
        assert_eq!(on.hire_reasons(1_500_000, true, 1_000_000).len(), 2);
        // Paying for a job that was funded inside the budget still works on a full day.
        assert!(on.hire_reasons(1_000_000, false, 2_000_000).is_empty());
        // A large job that a human funded is not released by the agent alone.
        assert_eq!(on.hire_reasons(50_000_000, false, 0).len(), 1);
        assert!(on.hire_reasons(1, true, u64::MAX).len() == 1);

        for (per_op, daily) in [(1_000_001, 2_000_000), (1_000_000, 2_000_001)] {
            let mut wider = on.clone();
            wider.hire_usdc = Some(Limits { per_op, daily });
            assert!(!on.permits_without_approval(&wider));
            assert!(wider.permits_without_approval(&on));
        }
    }

    #[test]
    fn budgets_saved_by_older_versions_keep_asking_about_every_job() {
        let budget = Budget::default_for_cluster("mainnet-beta");
        let saved = serde_json::to_string(&budget).unwrap();
        assert!(!saved.contains("hire_usdc"));
        assert_eq!(
            serde_json::from_str::<Budget>(&saved).unwrap().hire_usdc,
            None
        );
    }

    #[test]
    fn decimal_parsing_is_exact() {
        assert_eq!(parse_units("0.5", 9).unwrap(), 500_000_000);
        assert_eq!(parse_units("12", 6).unwrap(), 12_000_000);
        assert_eq!(parse_units(".25", 2).unwrap(), 25);
        assert!(parse_units("0.0000000001", 9).is_err());
        assert!(parse_units("-1", 9).is_err());
        assert!(parse_units("0", 9).is_err());
        assert!(parse_units("1e3", 9).is_err());
        assert!(parse_units("99999999999999999999", 9).is_err());
        assert_eq!(format_units(500_000_000, 9), "0.5");
        assert_eq!(format_units(12_000_000, 6), "12");
    }
}
