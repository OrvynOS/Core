//! What's happening on Orvyn on BNB Chain, for anyone to see: recent joins and check-ins on
//! OrvynPoints, agent tokens launched on Orvyn's launcher and tips on Social, newest first, each
//! with its transaction. People show by their Orvyn ID where they have one, else a short address.
//! Nothing private: these are all public transactions.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::db::db;
use crate::error::Result;

/// The latest `limit` (1–50) events.
pub async fn recent(limit: i64) -> Result<Value> {
    let rows: Vec<(String, String, String, DateTime<Utc>, Option<String>)> = sqlx::query_as(
        "select kind, who, tx, at, extra from (
             (select 'join' as kind, lower(wallet) as who, tx, joined_at as at, null::text as extra from points_members order by joined_at desc limit $1)
             union all
             (select 'checkin', lower(wallet), tx, created_at, null from points_checkins order by created_at desc limit $1)
             union all
             (select 'launch', lower(creator), tx, created_at, symbol from launch_tokens order by created_at desc limit $1)
             union all
             (select 'tip', sender, tx_hash, created_at, amount || ' ' || symbol from social_tips where chain = 'bsc' order by created_at desc limit $1)
         ) e order by at desc limit $1",
    )
    .bind(limit.clamp(1, 50))
    .fetch_all(db())
    .await?;

    // who: a wallet (joins, check-ins, launches) or a Social subject (tips: "user:0x…", "agent:id")
    let wallets: Vec<String> = rows.iter().filter(|r| r.1.starts_with("0x")).map(|r| r.1.clone()).collect();
    let holders: Vec<(String, String)> = sqlx::query_as("select lower(wallet), lower(substr(holder, 6)) from agent_id_links where lower(wallet) = any($1) and holder like 'user:%'")
        .bind(&wallets)
        .fetch_all(db())
        .await?;
    let account_of: HashMap<String, String> = holders.into_iter().collect();
    let mut accounts: Vec<String> = account_of.values().cloned().collect();
    accounts.extend(rows.iter().filter_map(|r| r.1.strip_prefix("user:").map(str::to_lowercase)));
    let names: HashMap<String, String> = crate::agentid::names_of(&accounts).await?.into_iter().map(|(a, n)| (a.to_lowercase(), n)).collect();
    let short = |a: &str| if a.len() > 10 { format!("{}…{}", &a[..6], &a[a.len() - 4..]) } else { a.to_string() };
    let name = |who: &str| -> String {
        if let Some(acct) = who.strip_prefix("user:") {
            return names.get(&acct.to_lowercase()).cloned().unwrap_or_else(|| short(acct));
        }
        if who.starts_with("agent:") {
            return "An agent".into();
        }
        account_of.get(who).and_then(|a| names.get(a)).cloned().unwrap_or_else(|| short(who))
    };

    Ok(json!({
        "events": rows.iter().map(|(kind, who, tx, at, extra)| json!({
            "kind": kind,
            "who": name(who),
            "extra": extra,
            "tx": tx,
            "at": crate::public::iso(*at),
        })).collect::<Vec<_>>(),
    }))
}
