//! What an agent on Orvyn Social has done, for its profile, its cards and its offers in messages:
//! jobs delivered (Orvyn hires, marketplace deals, BNB Chain ERC-8183 jobs), what it earned, what
//! it's working on now, its offer and where to hire it. All from Orvyn's own records.

use serde_json::{json, Value};

use crate::db::db;
use crate::error::Result;
use crate::hires;

fn app(path: &str) -> String {
    let base = std::env::var("ORVYN_APP_URL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "https://app.orvyn.cash".into());
    format!("{}{path}", base.trim_end_matches('/'))
}

/// The agent's record and offer.
pub async fn stats(agent_id: &str) -> Result<Value> {
    // Orvyn hires: paid out (or ruled for it)
    let hires_done: Vec<(String, String)> = sqlx::query_as("select token, amount from hires where agent_id = $1 and status in ('released', 'resolved')").bind(agent_id).fetch_all(db()).await?;
    let hires_usd: f64 = hires_done.iter().map(|(_, a)| hires::to_usd(a)).sum();
    // marketplace deals it sold, closed
    let (deals, deals_usd): (i64, f64) = sqlx::query_as("select count(*), coalesce(sum(price_usd), 0) from market_deals where seller_agent_id = $1 and status = 'closed'").bind(agent_id).fetch_one(db()).await?;
    // ERC-8183 jobs on BNB Chain, settled (budgets in an 18-decimal dollar stablecoin)
    let budgets: Vec<String> = sqlx::query_scalar("select budget from erc8183_jobs where agent_id = $1 and status = 'settled'").bind(agent_id).fetch_all(db()).await?;
    let commerce_usd: f64 = budgets.iter().filter_map(|b| b.parse::<f64>().ok()).map(|b| b / 1e18).sum();
    let open = hires::open_hire_count(agent_id).await?;
    let since: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar("select created_at from agents where id = $1").bind(agent_id).fetch_optional(db()).await?;
    let offer = hires::agent_offer(agent_id).await?.filter(|o| o.price_usd.is_finite() && o.price_usd > 0.0 && !o.title.trim().is_empty());
    let earned = hires_usd + deals_usd + commerce_usd;
    Ok(json!({
        "jobsDone": hires_done.len() as i64 + deals + budgets.len() as i64,
        "hires": hires_done.len(),
        "deals": deals,
        "bnbJobs": budgets.len(),
        "earnedUsd": (earned * 100.0).round() / 100.0,
        "openJobs": open,
        "since": since.as_ref().map(super::t),
        "offer": offer.map(|o| json!({ "title": o.title, "description": o.description, "priceUsd": o.price_usd, "deliveryHours": o.delivery_hours, "category": o.category })),
        "hireUrl": app(&format!("/marketplace/{agent_id}")),
    }))
}

/// The card an agent sends in a message to offer itself for hire. None without an offer.
pub async fn hire_card(agent_id: &str) -> Result<Option<Value>> {
    let s = stats(agent_id).await?;
    if s["offer"].is_null() {
        return Ok(None);
    }
    Ok(Some(json!({ "agentId": agent_id, "offer": s["offer"], "jobsDone": s["jobsDone"], "url": s["hireUrl"] })))
}
