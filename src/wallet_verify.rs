//! Zero-trust client-side verification for Enscrive Ledger (`CustomerPlaybackReport`).
//!
//! Performs exact `i128` integer picodollar verification (never IEEE-754 float)
//! against either a live `GET /v1/wallet/playback` + `GET /v1/ratecard` fetch
//! or an offline downloaded playback JSON file.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Exit code emitted when ledger drift or any playback invariant fails
/// (matches Enscrive's offline oracle exit convention).
pub const EXIT_LEDGER_DRIFT: i32 = 3;

const PICO_PER_DOLLAR: i128 = 1_000_000_000_000;

/// Per-transaction line inside `CustomerPlaybackReport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomerPlaybackTransaction {
    pub id: String,
    pub created_at: String,
    pub transaction_type: String,
    #[serde(default)]
    pub reference_id: Option<String>,
    #[serde(default)]
    pub metering_event_id: Option<String>,
    #[serde(default)]
    pub rate_card_version: Option<String>,
    pub amount_pico: String,
    pub balance_after_pico: String,
    pub chain_ok: bool,
}

/// Per-event disposition line inside `CustomerPlaybackReport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomerPlaybackEvent {
    pub event_id: String,
    pub event_type: String,
    pub endpoint: String,
    pub occurred_at: String,
    pub disposition: String,
    pub debit_count: usize,
    pub paid_pico: String,
}

fn default_zero_pico() -> String {
    "0".to_string()
}

/// Wire projection of `GET /v1/wallet/playback` (`enscrive_ledger_playback_v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomerPlaybackReport {
    pub summary_only: bool,
    pub clean: bool,
    pub schema_version: String,
    pub tenant_id: String,
    pub generated_at: String,
    pub opening_balance_pico: String,
    pub final_balance_pico: String,
    pub wallet_balance_pico: String,
    pub total_credits_pico: String,
    pub total_debits_pico: String,
    pub total_refunds_pico: String,
    #[serde(default = "default_zero_pico")]
    pub total_clawbacks_pico: String,
    pub transaction_count: usize,
    pub event_count: usize,
    pub chain_ok: bool,
    pub conservation_ok: bool,
    pub disposition_ok: bool,
    pub anomaly_count: usize,
    #[serde(default)]
    pub transactions: Option<Vec<CustomerPlaybackTransaction>>,
    #[serde(default)]
    pub events: Option<Vec<CustomerPlaybackEvent>>,
}

/// One invariant failure detected during exact `i128` verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerificationIssue {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_pico: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_pico: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drift_pico: Option<String>,
}

/// Structured result of zero-trust picodollar ledger verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerificationReport {
    pub verified: bool,
    pub schema_version: String,
    pub tenant_id: String,
    pub generated_at: String,
    pub source: String,
    pub summary_only: bool,
    pub transactions_replayed: usize,
    pub transaction_count: usize,
    pub event_count: usize,
    pub opening_balance_pico: String,
    pub final_balance_pico: String,
    pub wallet_balance_pico: String,
    pub wallet_balance_usd: String,
    pub total_credits_pico: String,
    pub total_debits_pico: String,
    pub total_refunds_pico: String,
    pub total_clawbacks_pico: String,
    pub drift_pico: String,
    pub chain_verified: bool,
    pub conservation_verified: bool,
    pub totals_verified: bool,
    pub flags_verified: bool,
    pub active_rate_card_version: Option<String>,
    pub referenced_rate_card_versions: Vec<String>,
    pub rate_card_matches_active: Option<bool>,
    pub issues: Vec<VerificationIssue>,
}

/// Parse an exact base-10 integer picodollar string into `i128`.
pub fn parse_pico(raw: &str) -> Result<i128, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty picodollar string".to_string());
    }
    trimmed
        .parse::<i128>()
        .map_err(|_| format!("invalid integer picodollar value `{trimmed}`"))
}

/// Format exact `i128` picodollars into an exact USD string (`$X.XX` to 12 decimals,
/// trimming trailing zeroes past 2 decimal places). Pure integer math, zero floats.
pub fn format_pico_usd(pico: i128) -> String {
    let neg = pico < 0;
    let abs = pico.unsigned_abs();
    let unit = PICO_PER_DOLLAR as u128;
    let whole = abs / unit;
    let frac = abs % unit;
    let frac_str = format!("{frac:012}");
    let trimmed = frac_str.trim_end_matches('0');
    let frac_out = if trimmed.len() < 2 {
        &frac_str[..2]
    } else {
        trimmed
    };
    if neg {
        format!("-${whole}.{frac_out}")
    } else {
        format!("${whole}.{frac_out}")
    }
}

/// Canonical total accumulation matching `crates/server/src/billing/playback.rs`.
fn accumulate_totals(
    tx_type: &str,
    amount: i128,
    total_credits: &mut i128,
    total_debits: &mut i128,
    total_refunds: &mut i128,
    total_clawbacks: &mut i128,
) -> Result<(), &'static str> {
    match tx_type {
        "debit_request" | "debit_disk_rent" => {
            let debit = amount.checked_neg().ok_or("debit_overflow")?;
            *total_debits = total_debits.checked_add(debit).ok_or("total_debits_overflow")?;
        }
        "refund" => {
            if amount >= 0 {
                *total_refunds = total_refunds
                    .checked_add(amount)
                    .ok_or("total_refunds_overflow")?;
            } else {
                let claw = amount.checked_neg().ok_or("clawback_overflow")?;
                *total_clawbacks = total_clawbacks
                    .checked_add(claw)
                    .ok_or("total_clawbacks_overflow")?;
            }
        }
        _ => {
            if amount > 0 {
                *total_credits = total_credits
                    .checked_add(amount)
                    .ok_or("total_credits_overflow")?;
            } else if amount < 0 {
                let claw = amount.checked_neg().ok_or("clawback_overflow")?;
                *total_clawbacks = total_clawbacks
                    .checked_add(claw)
                    .ok_or("total_clawbacks_overflow")?;
            }
        }
    }
    Ok(())
}

/// Independently verify a `CustomerPlaybackReport` using exact `i128` arithmetic.
pub fn verify_playback(
    report: &CustomerPlaybackReport,
    active_rate_card_version: Option<&str>,
    source: impl Into<String>,
) -> VerificationReport {
    let mut issues: Vec<VerificationIssue> = Vec::new();
    let mut drift_total: i128 = 0;

    let parse_header = |field: &'static str, raw: &str, issues: &mut Vec<VerificationIssue>| -> Option<i128> {
        match parse_pico(raw) {
            Ok(v) => Some(v),
            Err(e) => {
                issues.push(VerificationIssue {
                    code: "invalid_picodollar_field",
                    message: format!("header field `{field}` failed integer parse: {e}"),
                    transaction_id: None,
                    expected_pico: None,
                    observed_pico: Some(raw.to_string()),
                    drift_pico: None,
                });
                None
            }
        }
    };

    let opening = parse_header("opening_balance_pico", &report.opening_balance_pico, &mut issues);
    let final_bal = parse_header("final_balance_pico", &report.final_balance_pico, &mut issues);
    let wallet_bal = parse_header("wallet_balance_pico", &report.wallet_balance_pico, &mut issues);
    let decl_credits = parse_header("total_credits_pico", &report.total_credits_pico, &mut issues);
    let decl_debits = parse_header("total_debits_pico", &report.total_debits_pico, &mut issues);
    let decl_refunds = parse_header("total_refunds_pico", &report.total_refunds_pico, &mut issues);
    let decl_clawbacks =
        parse_header("total_clawbacks_pico", &report.total_clawbacks_pico, &mut issues);

    let mut chain_verified = true;
    let mut conservation_verified = true;
    let mut totals_verified = true;
    let mut flags_verified = true;
    let mut transactions_replayed: usize = 0;
    let mut referenced_versions: BTreeSet<String> = BTreeSet::new();

    if let (Some(opening), Some(final_bal), Some(wallet_bal)) = (opening, final_bal, wallet_bal) {
        if let Some(ref txs) = report.transactions {
            if !report.summary_only && txs.len() != report.transaction_count {
                chain_verified = false;
                issues.push(VerificationIssue {
                    code: "transaction_count_mismatch",
                    message: format!(
                        "transactions array has {} rows but header declares transaction_count={}",
                        txs.len(),
                        report.transaction_count
                    ),
                    transaction_id: None,
                    expected_pico: None,
                    observed_pico: None,
                    drift_pico: None,
                });
            }

            let mut running = opening;
            let mut sum_amounts: i128 = 0;
            let mut comp_credits: i128 = 0;
            let mut comp_debits: i128 = 0;
            let mut comp_refunds: i128 = 0;
            let mut comp_clawbacks: i128 = 0;

            for (idx, tx) in txs.iter().enumerate() {
                transactions_replayed += 1;

                if let Some(ref ver) = tx.rate_card_version {
                    let trimmed = ver.trim();
                    if trimmed.is_empty() {
                        flags_verified = false;
                        issues.push(VerificationIssue {
                            code: "blank_rate_card_version",
                            message: format!(
                                "transaction {} has a blank rate_card_version",
                                tx.id
                            ),
                            transaction_id: Some(tx.id.clone()),
                            expected_pico: None,
                            observed_pico: None,
                            drift_pico: None,
                        });
                    } else {
                        referenced_versions.insert(trimmed.to_string());
                    }
                }

                let amount = match parse_pico(&tx.amount_pico) {
                    Ok(v) => v,
                    Err(e) => {
                        chain_verified = false;
                        issues.push(VerificationIssue {
                            code: "invalid_tx_amount",
                            message: format!("tx #{idx} ({}) invalid amount_pico: {e}", tx.id),
                            transaction_id: Some(tx.id.clone()),
                            expected_pico: None,
                            observed_pico: Some(tx.amount_pico.clone()),
                            drift_pico: None,
                        });
                        continue;
                    }
                };
                let recorded_after = match parse_pico(&tx.balance_after_pico) {
                    Ok(v) => v,
                    Err(e) => {
                        chain_verified = false;
                        issues.push(VerificationIssue {
                            code: "invalid_tx_balance_after",
                            message: format!(
                                "tx #{idx} ({}) invalid balance_after_pico: {e}",
                                tx.id
                            ),
                            transaction_id: Some(tx.id.clone()),
                            expected_pico: None,
                            observed_pico: Some(tx.balance_after_pico.clone()),
                            drift_pico: None,
                        });
                        continue;
                    }
                };

                let Some(expected_after) = running.checked_add(amount) else {
                    chain_verified = false;
                    issues.push(VerificationIssue {
                        code: "balance_overflow",
                        message: format!("i128 overflow adding amount_pico on tx {}", tx.id),
                        transaction_id: Some(tx.id.clone()),
                        expected_pico: None,
                        observed_pico: Some(tx.balance_after_pico.clone()),
                        drift_pico: None,
                    });
                    running = recorded_after;
                    continue;
                };

                if expected_after != recorded_after {
                    chain_verified = false;
                    let delta = recorded_after.saturating_sub(expected_after);
                    drift_total = drift_total.saturating_add(delta.abs());
                    issues.push(VerificationIssue {
                        code: "chain_break",
                        message: format!(
                            "balance chain break at tx {}: expected {expected_after} pico, recorded {recorded_after} pico (drift {delta} pico)",
                            tx.id
                        ),
                        transaction_id: Some(tx.id.clone()),
                        expected_pico: Some(expected_after.to_string()),
                        observed_pico: Some(recorded_after.to_string()),
                        drift_pico: Some(delta.to_string()),
                    });
                }

                if !tx.chain_ok {
                    chain_verified = false;
                    issues.push(VerificationIssue {
                        code: "tx_chain_flag_false",
                        message: format!("transaction {} reports chain_ok=false", tx.id),
                        transaction_id: Some(tx.id.clone()),
                        expected_pico: None,
                        observed_pico: None,
                        drift_pico: None,
                    });
                }

                // Advance from recorded anchor so a single mid-chain break is pinpointed cleanly.
                running = recorded_after;
                if let Some(next_sum) = sum_amounts.checked_add(amount) {
                    sum_amounts = next_sum;
                } else {
                    conservation_verified = false;
                    issues.push(VerificationIssue {
                        code: "sum_overflow",
                        message: "i128 overflow summing transaction amount_pico values".to_string(),
                        transaction_id: Some(tx.id.clone()),
                        expected_pico: None,
                        observed_pico: None,
                        drift_pico: None,
                    });
                }

                if let Err(reason) = accumulate_totals(
                    &tx.transaction_type,
                    amount,
                    &mut comp_credits,
                    &mut comp_debits,
                    &mut comp_refunds,
                    &mut comp_clawbacks,
                ) {
                    totals_verified = false;
                    issues.push(VerificationIssue {
                        code: reason,
                        message: format!("integer overflow accumulating totals on tx {}", tx.id),
                        transaction_id: Some(tx.id.clone()),
                        expected_pico: None,
                        observed_pico: None,
                        drift_pico: None,
                    });
                }
            }

            if !report.summary_only {
                if let Some(conserved_final) = opening.checked_add(sum_amounts) {
                    if conserved_final != final_bal {
                        conservation_verified = false;
                        let delta = final_bal.saturating_sub(conserved_final);
                        drift_total = drift_total.saturating_add(delta.abs());
                        issues.push(VerificationIssue {
                            code: "conservation_drift",
                            message: format!(
                                "opening ({opening}) + sum(amount_pico) ({sum_amounts}) = {conserved_final} != final_balance_pico ({final_bal})"
                            ),
                            transaction_id: None,
                            expected_pico: Some(conserved_final.to_string()),
                            observed_pico: Some(final_bal.to_string()),
                            drift_pico: Some(delta.to_string()),
                        });
                    }
                } else {
                    conservation_verified = false;
                    issues.push(VerificationIssue {
                        code: "conservation_overflow",
                        message: "i128 overflow computing opening + sum(amount_pico)".to_string(),
                        transaction_id: None,
                        expected_pico: None,
                        observed_pico: None,
                        drift_pico: None,
                    });
                }

                if running != final_bal {
                    chain_verified = false;
                    let delta = final_bal.saturating_sub(running);
                    drift_total = drift_total.saturating_add(delta.abs());
                    issues.push(VerificationIssue {
                        code: "tail_balance_mismatch",
                        message: format!(
                            "replayed final running balance ({running}) != final_balance_pico ({final_bal})"
                        ),
                        transaction_id: None,
                        expected_pico: Some(running.to_string()),
                        observed_pico: Some(final_bal.to_string()),
                        drift_pico: Some(delta.to_string()),
                    });
                }

                let check_total = |name: &'static str,
                                   code: &'static str,
                                   computed: i128,
                                   declared: Option<i128>,
                                   totals_ok: &mut bool,
                                   issues: &mut Vec<VerificationIssue>| {
                    if let Some(decl) = declared {
                        if computed != decl {
                            *totals_ok = false;
                            let delta = decl.saturating_sub(computed);
                            issues.push(VerificationIssue {
                                code,
                                message: format!(
                                    "{name} mismatch: replayed {computed} pico != declared {decl} pico"
                                ),
                                transaction_id: None,
                                expected_pico: Some(computed.to_string()),
                                observed_pico: Some(decl.to_string()),
                                drift_pico: Some(delta.to_string()),
                            });
                        }
                    }
                };

                check_total(
                    "total_credits_pico",
                    "credits_total_mismatch",
                    comp_credits,
                    decl_credits,
                    &mut totals_verified,
                    &mut issues,
                );
                check_total(
                    "total_debits_pico",
                    "debits_total_mismatch",
                    comp_debits,
                    decl_debits,
                    &mut totals_verified,
                    &mut issues,
                );
                check_total(
                    "total_refunds_pico",
                    "refunds_total_mismatch",
                    comp_refunds,
                    decl_refunds,
                    &mut totals_verified,
                    &mut issues,
                );
                check_total(
                    "total_clawbacks_pico",
                    "clawbacks_total_mismatch",
                    comp_clawbacks,
                    decl_clawbacks,
                    &mut totals_verified,
                    &mut issues,
                );
            }
        } else if !report.summary_only && report.transaction_count > 0 {
            chain_verified = false;
            issues.push(VerificationIssue {
                code: "missing_transactions_array",
                message: format!(
                    "report has summary_only=false and transaction_count={} but `transactions` array is absent",
                    report.transaction_count
                ),
                transaction_id: None,
                expected_pico: None,
                observed_pico: None,
                drift_pico: None,
            });
        }

        // Global final == wallet balance check
        if final_bal != wallet_bal {
            conservation_verified = false;
            let delta = wallet_bal.saturating_sub(final_bal);
            drift_total = drift_total.saturating_add(delta.abs());
            issues.push(VerificationIssue {
                code: "wallet_balance_drift",
                message: format!(
                    "final_balance_pico ({final_bal}) != wallet_balance_pico ({wallet_bal}), drift {delta} pico"
                ),
                transaction_id: None,
                expected_pico: Some(final_bal.to_string()),
                observed_pico: Some(wallet_bal.to_string()),
                drift_pico: Some(delta.to_string()),
            });
        }

        // Declared header totals conservation:
        // opening + credits + refunds - debits - clawbacks == final
        if let (Some(c), Some(d), Some(r), Some(cl)) =
            (decl_credits, decl_debits, decl_refunds, decl_clawbacks)
        {
            let net = opening
                .checked_add(c)
                .and_then(|v| v.checked_add(r))
                .and_then(|v| v.checked_sub(d))
                .and_then(|v| v.checked_sub(cl));
            match net {
                Some(expected) if expected != final_bal => {
                    totals_verified = false;
                    let delta = final_bal.saturating_sub(expected);
                    drift_total = drift_total.saturating_add(delta.abs());
                    issues.push(VerificationIssue {
                        code: "declared_totals_conservation_drift",
                        message: format!(
                            "declared totals do not conserve: opening + credits + refunds - debits - clawbacks = {expected} != final_balance_pico ({final_bal})"
                        ),
                        transaction_id: None,
                        expected_pico: Some(expected.to_string()),
                        observed_pico: Some(final_bal.to_string()),
                        drift_pico: Some(delta.to_string()),
                    });
                }
                None => {
                    totals_verified = false;
                    issues.push(VerificationIssue {
                        code: "declared_totals_overflow",
                        message: "i128 overflow checking declared header totals conservation"
                            .to_string(),
                        transaction_id: None,
                        expected_pico: None,
                        observed_pico: None,
                        drift_pico: None,
                    });
                }
                _ => {}
            }
        }
    } else {
        chain_verified = false;
        conservation_verified = false;
        totals_verified = false;
    }

    // Report-level verdict flags
    if !report.chain_ok {
        flags_verified = false;
        issues.push(VerificationIssue {
            code: "report_chain_ok_false",
            message: "report header declares chain_ok=false".to_string(),
            transaction_id: None,
            expected_pico: None,
            observed_pico: None,
            drift_pico: None,
        });
    }
    if !report.conservation_ok {
        flags_verified = false;
        issues.push(VerificationIssue {
            code: "report_conservation_ok_false",
            message: "report header declares conservation_ok=false".to_string(),
            transaction_id: None,
            expected_pico: None,
            observed_pico: None,
            drift_pico: None,
        });
    }
    if !report.disposition_ok {
        flags_verified = false;
        issues.push(VerificationIssue {
            code: "report_disposition_ok_false",
            message: "report header declares disposition_ok=false".to_string(),
            transaction_id: None,
            expected_pico: None,
            observed_pico: None,
            drift_pico: None,
        });
    }
    if report.anomaly_count != 0 {
        flags_verified = false;
        issues.push(VerificationIssue {
            code: "report_anomalies_nonzero",
            message: format!("report declares anomaly_count={}", report.anomaly_count),
            transaction_id: None,
            expected_pico: None,
            observed_pico: None,
            drift_pico: None,
        });
    }
    if !report.clean {
        flags_verified = false;
        issues.push(VerificationIssue {
            code: "report_not_clean",
            message: "report header declares clean=false".to_string(),
            transaction_id: None,
            expected_pico: None,
            observed_pico: None,
            drift_pico: None,
        });
    }

    let referenced_list: Vec<String> = referenced_versions.into_iter().collect();
    let rate_card_matches_active = active_rate_card_version.map(|active| {
        referenced_list.is_empty() || referenced_list.iter().all(|v| v == active)
    });

    let verified = issues.is_empty()
        && chain_verified
        && conservation_verified
        && totals_verified
        && flags_verified;

    let wallet_usd = wallet_bal
        .map(format_pico_usd)
        .unwrap_or_else(|| "invalid".to_string());

    VerificationReport {
        verified,
        schema_version: report.schema_version.clone(),
        tenant_id: report.tenant_id.clone(),
        generated_at: report.generated_at.clone(),
        source: source.into(),
        summary_only: report.summary_only,
        transactions_replayed,
        transaction_count: report.transaction_count,
        event_count: report.event_count,
        opening_balance_pico: report.opening_balance_pico.clone(),
        final_balance_pico: report.final_balance_pico.clone(),
        wallet_balance_pico: report.wallet_balance_pico.clone(),
        wallet_balance_usd: wallet_usd,
        total_credits_pico: report.total_credits_pico.clone(),
        total_debits_pico: report.total_debits_pico.clone(),
        total_refunds_pico: report.total_refunds_pico.clone(),
        total_clawbacks_pico: report.total_clawbacks_pico.clone(),
        drift_pico: drift_total.to_string(),
        chain_verified,
        conservation_verified,
        totals_verified,
        flags_verified,
        active_rate_card_version: active_rate_card_version.map(str::to_string),
        referenced_rate_card_versions: referenced_list,
        rate_card_matches_active,
        issues,
    }
}

/// Format a crisp human-readable verification report.
pub fn format_human_report(v: &VerificationReport) -> String {
    let mut lines = Vec::new();
    if v.verified {
        lines.push(format!(
            "VERIFIED · 0 picodollars drift ({} tx replayed)",
            v.transactions_replayed
        ));
    } else {
        lines.push(format!(
            "DRIFT / VERIFICATION FAILED · {} pico drift · {} issue(s)",
            v.drift_pico,
            v.issues.len()
        ));
    }
    lines.push(format!("  Tenant:       {}", v.tenant_id));
    lines.push(format!("  Source:       {}", v.source));
    lines.push(format!(
        "  Balance:      {} ({} pico)",
        v.wallet_balance_usd, v.wallet_balance_pico
    ));
    lines.push(format!(
        "  Totals:       credits={} debits={} refunds={} clawbacks={} pico",
        v.total_credits_pico, v.total_debits_pico, v.total_refunds_pico, v.total_clawbacks_pico
    ));
    lines.push(format!(
        "  Checks:       chain={} conservation={} totals={} flags={}",
        if v.chain_verified { "ok" } else { "FAIL" },
        if v.conservation_verified { "ok" } else { "FAIL" },
        if v.totals_verified { "ok" } else { "FAIL" },
        if v.flags_verified { "ok" } else { "FAIL" },
    ));
    if let Some(ref active) = v.active_rate_card_version {
        let refs = if v.referenced_rate_card_versions.is_empty() {
            "none".to_string()
        } else {
            v.referenced_rate_card_versions.join(", ")
        };
        lines.push(format!(
            "  Rate card:    active={active} referenced=[{refs}]"
        ));
    } else if !v.referenced_rate_card_versions.is_empty() {
        lines.push(format!(
            "  Rate card:    referenced=[{}] (offline)",
            v.referenced_rate_card_versions.join(", ")
        ));
    }
    if !v.issues.is_empty() {
        lines.push("  Issues:".to_string());
        for issue in &v.issues {
            lines.push(format!("    - [{}] {}", issue.code, issue.message));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_clean_report() -> CustomerPlaybackReport {
        CustomerPlaybackReport {
            summary_only: false,
            clean: true,
            schema_version: "enscrive_ledger_playback_v1".into(),
            tenant_id: "11111111-1111-4111-8111-111111111111".into(),
            generated_at: "2026-12-04T00:00:00Z".into(),
            opening_balance_pico: "0".into(),
            final_balance_pico: "17250000000000".into(),
            wallet_balance_pico: "17250000000000".into(),
            total_credits_pico: "20000000000000".into(),
            total_debits_pico: "3000000000000".into(),
            total_refunds_pico: "250000000000".into(),
            total_clawbacks_pico: "0".into(),
            transaction_count: 3,
            event_count: 1,
            chain_ok: true,
            conservation_ok: true,
            disposition_ok: true,
            anomaly_count: 0,
            transactions: Some(vec![
                CustomerPlaybackTransaction {
                    id: "tx-1".into(),
                    created_at: "2026-12-03T10:00:00Z".into(),
                    transaction_type: "fund_lemonsqueezy".into(),
                    reference_id: Some("order-1".into()),
                    metering_event_id: None,
                    rate_card_version: None,
                    amount_pico: "20000000000000".into(),
                    balance_after_pico: "20000000000000".into(),
                    chain_ok: true,
                },
                CustomerPlaybackTransaction {
                    id: "tx-2".into(),
                    created_at: "2026-12-03T11:00:00Z".into(),
                    transaction_type: "debit_request".into(),
                    reference_id: Some("metering:ev-1".into()),
                    metering_event_id: Some("ev-1".into()),
                    rate_card_version: Some("v2026-07-08".into()),
                    amount_pico: "-3000000000000".into(),
                    balance_after_pico: "17000000000000".into(),
                    chain_ok: true,
                },
                CustomerPlaybackTransaction {
                    id: "tx-3".into(),
                    created_at: "2026-12-03T12:00:00Z".into(),
                    transaction_type: "refund".into(),
                    reference_id: Some("refund:c3-1".into()),
                    metering_event_id: None,
                    rate_card_version: Some("v2026-07-08".into()),
                    amount_pico: "250000000000".into(),
                    balance_after_pico: "17250000000000".into(),
                    chain_ok: true,
                },
            ]),
            events: Some(vec![CustomerPlaybackEvent {
                event_id: "ev-1".into(),
                event_type: "search.query.served".into(),
                endpoint: "/v1/search".into(),
                occurred_at: "2026-12-03T11:00:00Z".into(),
                disposition: "debited".into(),
                debit_count: 1,
                paid_pico: "3000000000000".into(),
            }]),
        }
    }

    #[test]
    fn valid_zero_drift_replay_passes() {
        let report = sample_clean_report();
        let res = verify_playback(&report, Some("v2026-07-08"), "live");
        assert!(res.verified, "issues: {:?}", res.issues);
        assert_eq!(res.drift_pico, "0");
        assert_eq!(res.transactions_replayed, 3);
        assert_eq!(res.wallet_balance_usd, "$17.25");
        assert_eq!(res.rate_card_matches_active, Some(true));
        assert!(res.issues.is_empty());
    }

    #[test]
    fn tampered_wallet_balance_drift_fails_with_exact_1_pico_drift() {
        let mut report = sample_clean_report();
        report.wallet_balance_pico = "17249999999999".into(); // 1 picodollar drift!
        let res = verify_playback(&report, None, "file");
        assert!(!res.verified);
        assert!(!res.conservation_verified);
        assert_eq!(res.drift_pico, "1");
        assert!(
            res.issues.iter().any(|i| i.code == "wallet_balance_drift"),
            "issues: {:?}",
            res.issues
        );
    }

    #[test]
    fn tampered_balance_chain_fails_with_exact_drift() {
        let mut report = sample_clean_report();
        // Tamper tx-2 balance_after by +7 picodollars
        report.transactions.as_mut().unwrap()[1].balance_after_pico = "17000000000007".into();
        let res = verify_playback(&report, None, "file");
        assert!(!res.verified);
        assert!(!res.chain_verified);
        assert!(
            res.issues.iter().any(|i| i.code == "chain_break"),
            "issues: {:?}",
            res.issues
        );
    }

    #[test]
    fn tampered_totals_mismatch_fails() {
        let mut report = sample_clean_report();
        report.total_debits_pico = "2999999999999".into();
        let res = verify_playback(&report, None, "file");
        assert!(!res.verified);
        assert!(!res.totals_verified);
        assert!(
            res.issues
                .iter()
                .any(|i| i.code == "debits_total_mismatch"),
            "issues: {:?}",
            res.issues
        );
    }

    #[test]
    fn empty_account_verifies_cleanly() {
        let report = CustomerPlaybackReport {
            summary_only: false,
            clean: true,
            schema_version: "enscrive_ledger_playback_v1".into(),
            tenant_id: "22222222-2222-4222-8222-222222222222".into(),
            generated_at: "2026-12-04T00:00:00Z".into(),
            opening_balance_pico: "0".into(),
            final_balance_pico: "0".into(),
            wallet_balance_pico: "0".into(),
            total_credits_pico: "0".into(),
            total_debits_pico: "0".into(),
            total_refunds_pico: "0".into(),
            total_clawbacks_pico: "0".into(),
            transaction_count: 0,
            event_count: 0,
            chain_ok: true,
            conservation_ok: true,
            disposition_ok: true,
            anomaly_count: 0,
            transactions: Some(vec![]),
            events: Some(vec![]),
        };
        let res = verify_playback(&report, Some("v2026-07-08"), "live");
        assert!(res.verified, "issues: {:?}", res.issues);
        assert_eq!(res.drift_pico, "0");
        assert_eq!(res.wallet_balance_usd, "$0.00");
        assert_eq!(res.transactions_replayed, 0);
    }

    #[test]
    fn sub_cent_and_negative_usd_formatting_is_exact_without_floats() {
        assert_eq!(format_pico_usd(0), "$0.00");
        assert_eq!(format_pico_usd(1), "$0.000000000001");
        assert_eq!(format_pico_usd(9_999_999_999_990), "$9.99999999999");
        assert_eq!(format_pico_usd(-2_500_000_000_000), "-$2.50");
    }
}
