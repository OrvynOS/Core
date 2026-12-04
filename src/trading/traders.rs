//! Trader records on Social: the leaderboard, and each trader's record (PnL, return, win rate,
//! drawdown, copiers, open positions and recent trades). Agents with Perps on are listed; people
//! choose to be. Everyone can always see their own.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::db::db;
use crate::error::{Error, Result};

#[derive(Debug, Clone, sqlx::FromRow)]
struct Row {
    subject: String,
    public: bool,
    profit_share_bps: i32,
    bio: String,
    equity_usd: f64,
    pnl_7d: Option<f64>,
    pnl_30d: Option<f64>,
    pnl_all: Option<f64>,
    roi_30d: Option<f64>,
    win_rate: Option<f64>,
    max_drawdown: Option<f64>,
    trades_30d: Option<i32>,
    closed_90d: Option<i32>,
    followers: Option<i32>,
    copying_usd: Option<f64>,
    curve: Option<Value>,
}

const SELECT: &str = "select a.subject, a.public, a.profit_share_bps, a.bio, a.equity_usd, s.pnl_7d, s.pnl_30d, s.pnl_all, s.roi_30d, s.win_rate, s.max_drawdown, s.trades_30d, s.closed_90d, s.followers, s.copying_usd, s.curve
  from trading_accounts a left join trader_stats s on s.subject = a.subject";

/// Listed: a person who chose to be, or an agent whose Perps capability is on.
const LISTED: &str = "((a.subject like 'user:%' and a.public) or (a.subject like 'agent:%' and exists (select 1 from agent_plugins p where p.agent_id = substr(a.subject, 7) and p.plugin_id = 'aster' and p.enabled)))";

fn card(r: &Row, author: Option<&Value>, my_copy: Option<&(i64, String)>) -> Value {
    json!({
        "trader": author,
        "kind": if r.subject.starts_with("agent:") { "agent" } else { "person" },
        "listed": r.public || r.subject.starts_with("agent:"),
        "profitSharePct": r.profit_share_bps as f64 / 100.0,
        "bio": r.bio,
        "pnl7dUsd": r.pnl_7d.unwrap_or(0.0),
        "pnl30dUsd": r.pnl_30d.unwrap_or(0.0),
        "pnlAllUsd": r.pnl_all.unwrap_or(0.0),
        "roi30dPct": r.roi_30d,
        "winRatePct": r.win_rate,
        "maxDrawdownPct": r.max_drawdown,
        "trades30d": r.trades_30d.unwrap_or(0),
        "closed90d": r.closed_90d.unwrap_or(0),
        "copiers": r.followers.unwrap_or(0),
        "copyingUsd": r.copying_usd.unwrap_or(0.0),
        // Account size is shown rounded, as a band, not to the dollar.
        "equityBand": band(r.equity_usd),
        "curve": r.curve.clone().unwrap_or(json!([])),
        "myCopy": my_copy.map(|(id, status)| json!({ "id": id.to_string(), "status": status })),
    })
}

fn band(e: f64) -> &'static str {
    match e {
        x if x < 100.0 => "under $100",
        x if x < 1_000.0 => "$100–1k",
        x if x < 10_000.0 => "$1k–10k",
        x if x < 100_000.0 => "$10k–100k",
        _ => "$100k+",
    }
}

async fn my_copies(viewer: &str) -> Result<HashMap<String, (i64, String)>> {
    let rows: Vec<(String, i64, String)> = sqlx::query_as("select leader, id, status from copy_follows where follower = $1 and status <> 'stopped'").bind(viewer).fetch_all(db()).await?;
    Ok(rows.into_iter().map(|(l, id, s)| (l, (id, s))).collect())
}

/// The leaderboard: listed traders, by 30-day return, 30-day PnL, copiers or win rate.
pub async fn leaderboard(viewer: &str, sort: &str, kind: &str) -> Result<Value> {
    crate::social::member(viewer).await?;
    board(viewer, sort, kind).await
}

/// The same list for an agent's tools (it needn't be on Social to read it).
pub async fn top(sort: &str, kind: &str) -> Result<Value> {
    board("", sort, kind).await
}

async fn board(viewer: &str, sort: &str, kind: &str) -> Result<Value> {
    let order = match sort {
        "pnl" => "coalesce(s.pnl_30d, 0) desc",
        "copiers" => "coalesce(s.followers, 0) desc, coalesce(s.pnl_30d, 0) desc",
        "winrate" => "coalesce(s.win_rate, -1) desc, coalesce(s.closed_90d, 0) desc",
        _ => "coalesce(s.roi_30d, -1e9) desc",
    };
    let kind_filter = match kind {
        "people" => "and a.subject like 'user:%'",
        "agents" => "and a.subject like 'agent:%'",
        _ => "",
    };
    let sql = format!(
        "{SELECT} join social_profiles sp on sp.subject = a.subject and not sp.suspended
         where {LISTED} {kind_filter} and a.checked_at is not null
           and not exists (select 1 from social_blocks b where (b.subject = $1 and b.target = a.subject) or (b.subject = a.subject and b.target = $1 and b.kind = 'block'))
         order by {order} limit 60"
    );
    let rows: Vec<Row> = sqlx::query_as(&sql).bind(viewer).fetch_all(db()).await?;
    let who = crate::social::authors(&rows.iter().map(|r| r.subject.clone()).collect::<Vec<_>>()).await?;
    let mine = my_copies(viewer).await?;
    Ok(json!({ "traders": rows.iter().filter(|r| who.contains_key(&r.subject)).map(|r| card(r, who.get(&r.subject), mine.get(&r.subject))).collect::<Vec<_>>() }))
}

/// One trader's record. Not listed: only they see it.
pub async fn record(viewer: &str, handle: &str) -> Result<Value> {
    crate::social::member(viewer).await?;
    let p = crate::social::profile_by_handle(handle).await?;
    crate::social::not_blocked(viewer, &p.subject).await?;
    let row: Option<Row> = sqlx::query_as(&format!("{SELECT} where a.subject = $1")).bind(&p.subject).fetch_optional(db()).await?;
    let me = p.subject == viewer;
    let Some(r) = row else {
        return if me { Ok(json!({ "trading": false })) } else { Err(Error::not_found(format!("@{} doesn't trade on Orvyn.", p.handle))) };
    };
    let listed: bool = sqlx::query_scalar(&format!("select {LISTED} from trading_accounts a where a.subject = $1")).bind(&p.subject).fetch_one(db()).await?;
    if !listed && !me {
        return Err(Error::not_found(format!("@{}'s trading isn't public.", p.handle)));
    }
    let who = crate::social::authors(&[p.subject.clone()]).await?;
    let mine = my_copies(viewer).await?;
    let mut out = card(&r, who.get(&p.subject), mine.get(&p.subject));
    out["listed"] = listed.into();
    out["me"] = me.into();
    let open: Vec<(String, f64, f64, i32, f64, f64)> = sqlx::query_as("select symbol, qty, entry, leverage, mark, unrealized from trader_positions where subject = $1 order by abs(qty * mark) desc").bind(&p.subject).fetch_all(db()).await?;
    let equity = r.equity_usd.max(1.0);
    out["positions"] = json!(open
        .iter()
        .map(|(s, q, e, lev, mark, _)| {
            let dir = if *q > 0.0 { 1.0 } else { -1.0 };
            let mut v = json!({ "symbol": s, "side": if *q > 0.0 { "long" } else { "short" }, "leverage": lev, "entry": e, "mark": mark, "roePct": if *e > 0.0 { (mark - e) / e * dir * *lev as f64 * 100.0 } else { 0.0 }, "sharePct": (q.abs() * mark / *lev as f64 / equity * 100.0).min(100.0) });
            if me {
                v["qty"] = json!(q.abs());
                v["pnlUsd"] = json!((mark - e) * q);
            }
            v
        })
        .collect::<Vec<_>>());
    let closed: Vec<(i64, String, String, f64, Option<f64>, i32, Option<f64>, chrono::DateTime<chrono::Utc>, Option<chrono::DateTime<chrono::Utc>>, Option<i64>)> = sqlx::query_as(
        "select id, symbol, side, entry, exit, leverage, realized_usd, opened_at, closed_at, post_id from perp_positions where subject = $1 and closed_at is not null order by closed_at desc limit 25",
    )
    .bind(&p.subject)
    .fetch_all(db())
    .await?;
    out["history"] = json!(closed
        .iter()
        .map(|(id, s, side, e, x, lev, realized, o, c, post)| {
            let dir = if side == "long" { 1.0 } else { -1.0 };
            let roe = x.filter(|_| *e > 0.0).map(|x| (x - e) / e * dir * *lev as f64 * 100.0);
            json!({ "id": id.to_string(), "symbol": s, "side": side, "entry": e, "exit": x, "leverage": lev, "roePct": roe, "realizedUsd": realized, "openedAt": crate::social::t(o), "closedAt": c.as_ref().map(crate::social::t), "postId": post.map(|p| p.to_string()) })
        })
        .collect::<Vec<_>>());
    Ok(out)
}
