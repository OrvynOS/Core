//! Cancelling an Orvyn agent, and the refund of its hosting payments.
//!
//! The refund window starts with the agent's first hosting payment:
//! - 3 days when its token was launched with Orvyn's launcher, or it has no token;
//! - 24 hours when its token was launched on four.meme or Flap.
//! Cancelled inside the window, every hosting payment comes back to whoever paid it. Only the
//! registry's owner can send money out of it, so a refund waits for an admin (the orvyn.ai holder,
//! or ORVYN_ADMIN_ACCOUNTS): Orvyn's owner wallet sends it, and the refund is marked paid when the
//! registry's RevenueWithdrawn to the payer is seen. Binance Pay payments go back through Binance Pay.
//! An agent's launch points (agent and token) land only once its window has passed.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol_types::SolEvent;
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use crate::billing::{registry_contract, OrvynRegistry, NATIVE_TOKEN};
use crate::db::{db, log_agent, Agent, AgentLogKind, Invoice};
use crate::error::{Error, Result};
use crate::invoices::BINANCE_PAY_TOKEN;

/// The refund window for an agent, in hours: 24 for a four.meme or Flap token, else 72.
pub fn window_hours(agent: &Agent) -> i64 {
    let token = agent.token_address.as_deref().is_some_and(|t| !t.is_empty());
    if token && matches!(agent.launchpad.as_str(), "fourmeme" | "flap") { 24 } else { 72 }
}

/// When the window starts: the first hosting payment (none yet: nothing to refund).
async fn window_start(agent_id: &str) -> Result<Option<DateTime<Utc>>> {
    Ok(sqlx::query_scalar("select min(paid_at) from invoices where agent_id = $1").bind(agent_id).fetch_one(db()).await?)
}

/// SQL for "this agent's refund window has passed and it wasn't cancelled", for the points sources
/// (`a` is the agents row).
pub fn window_passed_sql() -> &'static str {
    "a.cancelled_at is null and exists (select 1 from invoices i where i.agent_id = a.id)
     and now() > (select min(i.paid_at) from invoices i where i.agent_id = a.id)
       + case when coalesce(a.token_address, '') <> '' and a.launchpad in ('fourmeme', 'flap') then interval '24 hours' else interval '72 hours' end"
}

fn launchpad_name(agent: &Agent) -> &'static str {
    match (agent.token_address.as_deref().is_some_and(|t| !t.is_empty()), agent.launchpad.as_str()) {
        (false, _) => "no token",
        (true, "fourmeme") => "four.meme",
        (true, "flap") => "Flap",
        (true, "orvyn") => "Orvyn's launcher",
        (true, _) => "another launchpad",
    }
}

fn item(inv: &Invoice) -> Value {
    let binance_pay = inv.token.eq_ignore_ascii_case(BINANCE_PAY_TOKEN);
    json!({
        "paymentIndex": inv.payment_index,
        "payer": inv.payer,
        "token": inv.token,
        "symbol": inv.symbol,
        "amount": inv.amount,
        "decimals": inv.decimals,
        "paidAt": crate::public::iso(inv.paid_at),
        "via": if binance_pay { "binance-pay" } else { "registry" },
        "paidTx": Value::Null,
    })
}

/// What cancelling this agent now would mean: is it inside the window, until when, and what comes back.
pub async fn preview(agent: &Agent) -> Result<Value> {
    crate::invoices::sync_invoices(&agent.id).await.ok();
    let hours = window_hours(agent);
    let start = window_start(&agent.id).await?;
    let ends = start.map(|s| s + Duration::hours(hours));
    let inside = ends.is_some_and(|e| Utc::now() <= e);
    let invoices: Vec<Invoice> = sqlx::query_as("select * from invoices where agent_id = $1 order by payment_index").bind(&agent.id).fetch_all(db()).await?;
    let cancelled: Option<DateTime<Utc>> = sqlx::query_scalar("select cancelled_at from agents where id = $1").bind(&agent.id).fetch_one(db()).await?;
    let refund: Option<Value> = sqlx::query_scalar("select to_jsonb(r) from agent_refunds r where agent_id = $1").bind(&agent.id).fetch_optional(db()).await?;
    Ok(json!({
        "cancelled": cancelled.map(crate::public::iso),
        "windowHours": hours,
        "launchpad": launchpad_name(agent),
        "windowEnds": ends.map(crate::public::iso),
        "refundable": inside && !invoices.is_empty(),
        "payments": invoices.iter().map(item).collect::<Vec<_>>(),
        "refund": refund,
    }))
}

/// Cancel an agent for its owner: it stops for good (its host is taken down, nothing runs for it),
/// and inside the window a refund of its hosting payments is opened for an admin to send.
pub async fn cancel(agent: Agent, owner: &str) -> Result<Value> {
    if !agent.owner_account_id.eq_ignore_ascii_case(owner) {
        return Err(Error::forbidden("Only the agent's creator can cancel it."));
    }
    let already: Option<DateTime<Utc>> = sqlx::query_scalar("select cancelled_at from agents where id = $1").bind(&agent.id).fetch_one(db()).await?;
    if already.is_some() {
        return Err(Error::conflict("This agent is already cancelled."));
    }
    let before = preview(&agent).await?;
    sqlx::query("update agents set cancelled_at = now(), status = 'cancelled', status_detail = 'Cancelled by its owner' where id = $1").bind(&agent.id).execute(db()).await?;
    if let Err(e) = crate::hosting::destroy_host(&agent).await {
        eprintln!("[cancel] {}: host: {}", agent.id, e.message);
    }
    let _ = log_agent(&agent.id, AgentLogKind::Launch, "Cancelled by its owner. Its host is taken down and nothing runs for it any more.").await;
    if before["refundable"].as_bool() == Some(true) {
        let items = before["payments"].clone();
        sqlx::query("insert into agent_refunds (agent_id, account_id, window_hours, launchpad, items) values ($1, $2, $3, $4, $5) on conflict (agent_id) do nothing")
            .bind(&agent.id)
            .bind(owner.to_lowercase())
            .bind(window_hours(&agent) as i32)
            .bind(launchpad_name(&agent))
            .bind(&items)
            .execute(db())
            .await?;
    }
    preview(&agent).await
}

/// Refunds for admins: pending first, then the latest decided.
pub async fn list(admin: &str) -> Result<Value> {
    if !crate::social::safety::is_admin(admin).await {
        return Err(Error::forbidden("Only Orvyn's admins can see refunds."));
    }
    let rows: Vec<Value> = sqlx::query_scalar(
        "select to_jsonb(r) || jsonb_build_object('agentName', a.name, 'symbol', a.symbol) from agent_refunds r left join agents a on a.id = r.agent_id
         order by (r.status = 'pending') desc, r.requested_at desc limit 200",
    )
    .fetch_all(db())
    .await?;
    Ok(json!({ "refunds": rows, "registry": registry_contract().ok().map(|r| format!("{r:#x}")) }))
}

/// An admin's decision: "paid" (with the transaction, when it was sent some other way) or "declined".
pub async fn decide(admin: &str, id: i32, status: &str, note: Option<&str>) -> Result<Value> {
    if !crate::social::safety::is_admin(admin).await {
        return Err(Error::forbidden("Only Orvyn's admins can decide refunds."));
    }
    if !matches!(status, "paid" | "declined") {
        return Err(Error::invalid("status is paid or declined"));
    }
    let n = sqlx::query("update agent_refunds set status = $2, note = coalesce($3, note), decided_at = now(), decided_by = $4 where id = $1 and status = 'pending'")
        .bind(id)
        .bind(status)
        .bind(note)
        .bind(admin)
        .execute(db())
        .await?;
    if n.rows_affected() == 0 {
        return Err(Error::not_found("No pending refund with that id."));
    }
    list(admin).await
}

/// Mark refund items paid when the registry's owner has sent them: a RevenueWithdrawn of the same
/// token and amount to the payer, after the refund was asked for. A refund is paid once every
/// registry item is. Run by the orchestrator.
pub async fn watch_payouts() -> Result<u64> {
    let pending: Vec<(i32, Value, DateTime<Utc>)> = sqlx::query_as("select id, items, requested_at from agent_refunds where status = 'pending'").fetch_all(db()).await?;
    if pending.is_empty() {
        return Ok(0);
    }
    let Ok(registry) = registry_contract() else { return Ok(0) };
    let head = crate::evm::bsc().get_block_number().await.map_err(crate::evm::rpc_error)?;
    let (logs, reached) = crate::chain_scan::logs("refund-payouts", &[registry], &[OrvynRegistry::RevenueWithdrawn::SIGNATURE_HASH], head.saturating_sub(2_000), head).await?;
    let mut seen: Vec<(Address, U256, Address, String)> = vec![];
    for log in logs {
        if let Ok(e) = OrvynRegistry::RevenueWithdrawn::decode_log(&log.inner) {
            seen.push((e.token, e.amount, e.receiver, log.transaction_hash.map(|h| format!("{h:#x}")).unwrap_or_default()));
        }
    }
    let mut done = 0;
    for (id, mut items, _) in pending {
        let mut all = true;
        if let Some(list) = items.as_array_mut() {
            for it in list.iter_mut() {
                if !it["paidTx"].is_null() {
                    continue;
                }
                if it["via"] != "registry" {
                    // Binance Pay goes back through Binance Pay: an admin marks the refund paid
                    all = false;
                    continue;
                }
                let token: Address = it["token"].as_str().unwrap_or("").parse().unwrap_or_default();
                let token = if it["token"].as_str() == Some(NATIVE_TOKEN) { Address::ZERO } else { token };
                let payer: Address = it["payer"].as_str().unwrap_or("").parse().unwrap_or_default();
                let amount: U256 = it["amount"].as_str().unwrap_or("0").parse().unwrap_or_default();
                if let Some(i) = seen.iter().position(|(t, a, r, _)| *t == token && *a == amount && *r == payer) {
                    it["paidTx"] = json!(seen.remove(i).3);
                } else {
                    all = false;
                }
            }
        }
        sqlx::query("update agent_refunds set items = $2 where id = $1").bind(id).bind(&items).execute(db()).await?;
        if all {
            sqlx::query("update agent_refunds set status = 'paid', decided_at = now(), decided_by = 'registry' where id = $1 and status = 'pending'").bind(id).execute(db()).await?;
            done += 1;
        }
    }
    crate::chain_scan::set_cursor("refund-payouts", reached).await?;
    Ok(done)
}
