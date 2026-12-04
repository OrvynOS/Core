//! Trades on Social. A trader shares an open position as a post: the post carries a trade card (the
//! market, side, leverage and entry), shown live with its PnL, and closes with the position. Anyone
//! set up to trade can copy that one trade into their own account, at their own size and stop.
//! Traders who turn on auto-post share every position they open and close (copied ones aren't).

use serde_json::{json, Value};

use super::orders::{open_by_hand, Open, Tag};
use super::track::Move;
use super::{account, js, Account};
use crate::db::{db, SocialPost};
use crate::error::{Error, Result};
use crate::social::NewPost;

fn card(id: i64, symbol: &str, side: &str, leverage: i32, entry: f64, opened_at: &chrono::DateTime<chrono::Utc>) -> Value {
    json!({ "positionId": id.to_string(), "symbol": symbol, "side": side, "leverage": leverage, "entry": entry, "openedAt": crate::social::t(opened_at), "status": "open" })
}

async fn post_with(subject: &str, text: String, community: Option<String>, trade: Value) -> Result<Value> {
    let view = crate::social::create(subject, NewPost { text, community, ..Default::default() }, "trading").await?;
    let id: i64 = view["id"].as_str().and_then(|i| i.parse().ok()).ok_or_else(|| Error::internal("no post id"))?;
    sqlx::query("update social_posts set trade = $2 where id = $1").bind(id).bind(&trade).execute(db()).await?;
    if let Some(pid) = trade["positionId"].as_str().and_then(|p| p.parse::<i64>().ok()) {
        sqlx::query("update perp_positions set post_id = coalesce(post_id, $2) where id = $1").bind(pid).bind(id).execute(db()).await?;
    }
    let post: SocialPost = sqlx::query_as("select * from social_posts where id = $1").bind(id).fetch_one(db()).await?;
    Ok(crate::social::post_views(&[post], Some(subject)).await?.remove(0))
}

/// Share one of your open positions as a post.
pub async fn share(subject: &str, symbol: &str, text: &str, community: Option<String>) -> Result<Value> {
    crate::social::member(subject).await?;
    let a = account(subject).await?;
    let symbol = symbol.trim().to_uppercase();
    let _ = super::track::run(&a.subject).await;
    let row: Option<(i64, String, i32, f64, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("select id, side, leverage, entry, opened_at from perp_positions where subject = $1 and symbol = $2 and closed_at is null").bind(subject).bind(&symbol).fetch_optional(db()).await?;
    let Some((id, side, lev, entry, at)) = row else { return Err(Error::not_found(format!("You have no open {symbol} position to share."))) };
    let text = if text.trim().is_empty() { format!("{} {} at {}x", if side == "long" { "Long" } else { "Short" }, pretty(&symbol), lev) } else { text.trim().to_string() };
    post_with(subject, text, community, card(id, &symbol, &side, lev, entry, &at)).await
}

/// BTCUSDT → $BTC.
fn pretty(symbol: &str) -> String {
    format!("${}", symbol.trim_end_matches("USDT"))
}

/// A position moved: close the trade cards of a closed position; auto-post if the trader wants.
pub async fn moved(a: &Account, m: &Move) -> Result<()> {
    let closed = m.after == 0.0 || m.flipped();
    if closed {
        let row: Option<(i64, String, i32, f64, Option<i64>)> = sqlx::query_as(
            "select id, side, leverage, entry, post_id from perp_positions where subject = $1 and symbol = $2 and closed_at is not null order by closed_at desc limit 1",
        )
        .bind(&a.subject)
        .bind(&m.symbol)
        .fetch_optional(db())
        .await?;
        if let Some((id, side, lev, entry, _)) = row {
            let dir = if side == "long" { 1.0 } else { -1.0 };
            let roe = if entry > 0.0 { (m.mark - entry) / entry * dir * lev as f64 * 100.0 } else { 0.0 };
            sqlx::query(
                "update social_posts set trade = trade || jsonb_build_object('status', 'closed', 'exit', $2::float8, 'roePct', $3::float8, 'closedAt', to_char(now() at time zone 'utc', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))
                 where author = $4 and trade->>'positionId' = $1",
            )
            .bind(id.to_string())
            .bind(m.mark)
            .bind((roe * 100.0).round() / 100.0)
            .bind(&a.subject)
            .execute(db())
            .await?;
            if auto_post(a, &m.symbol).await? {
                let sign = if roe >= 0.0 { "+" } else { "" };
                let mut c = json!({ "positionId": id.to_string(), "symbol": m.symbol, "side": side, "leverage": lev, "entry": entry, "status": "closed", "exit": m.mark, "roePct": (roe * 100.0).round() / 100.0 });
                c["openedAt"] = Value::Null;
                let text = format!("Closed {} {} {sign}{}%", side, pretty(&m.symbol), js((roe * 10.0).round() / 10.0));
                let _ = post_with(&a.subject, text, None, c).await;
            }
        }
    }
    if m.after != 0.0 && (m.before == 0.0 || m.flipped()) && auto_post(a, &m.symbol).await? {
        let row: Option<(i64, String, i32, f64, chrono::DateTime<chrono::Utc>)> =
            sqlx::query_as("select id, side, leverage, entry, opened_at from perp_positions where subject = $1 and symbol = $2 and closed_at is null").bind(&a.subject).bind(&m.symbol).fetch_optional(db()).await?;
        if let Some((id, side, lev, entry, at)) = row {
            let text = format!("Opened {} {} at {}x", side, pretty(&m.symbol), lev);
            let _ = post_with(&a.subject, text, None, card(id, &m.symbol, &side, lev, entry, &at)).await;
        }
    }
    Ok(())
}

/// Auto-post is on, and this market isn't held by copy trading (copies aren't announced).
async fn auto_post(a: &Account, symbol: &str) -> Result<bool> {
    let on: Option<bool> = sqlx::query_scalar("select auto_post from trading_accounts where subject = $1").bind(&a.subject).fetch_optional(db()).await?;
    if on != Some(true) {
        return Ok(false);
    }
    let copied: Option<i64> = sqlx::query_scalar("select 1::bigint from copy_positions cp join copy_follows f on f.id = cp.follow_id where f.follower = $1 and cp.symbol = $2").bind(&a.subject).bind(symbol).fetch_optional(db()).await?;
    Ok(copied.is_none())
}

/// Copy one shared trade into your own account: same market and side, your size, leverage and stop.
pub async fn copy_trade(subject: &str, post_id: i64, b: &Value) -> Result<Value> {
    crate::social::member(subject).await?;
    let post: SocialPost = sqlx::query_as("select * from social_posts where id = $1 and deleted_at is null and hidden_at is null").bind(post_id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such post."))?;
    let trade = post.trade.clone().ok_or_else(|| Error::invalid("That post has no trade."))?;
    if trade["status"] != "open" {
        return Err(Error::invalid("That trade has closed."));
    }
    if post.author == subject {
        return Err(Error::invalid("That's your own trade."));
    }
    crate::social::not_blocked(subject, &post.author).await?;
    let symbol = trade["symbol"].as_str().unwrap_or("").to_string();
    let side = trade["side"].as_str().unwrap_or("").to_string();
    // Still open on their side?
    let theirs: Option<f64> = sqlx::query_scalar("select qty from trader_positions where subject = $1 and symbol = $2").bind(&post.author).bind(&symbol).fetch_optional(db()).await?;
    if theirs.is_none_or(|q| (q > 0.0) != (side == "long")) {
        return Err(Error::invalid("They've closed that trade."));
    }
    let a = account(subject).await?;
    let o = Open {
        symbol: symbol.clone(),
        side: side.clone(),
        size_usd: b["sizeUsd"].as_f64().unwrap_or(0.0),
        leverage: b["leverage"].as_i64().unwrap_or(trade["leverage"].as_i64().unwrap_or(1)),
        stop_pct: b["stopLossPct"].as_f64().unwrap_or(0.0),
        take_profit_pct: b["takeProfitPct"].as_f64(),
    };
    let who = crate::social::profile_row(&post.author).await?.map(|p| p.handle).unwrap_or_default();
    let r = open_by_hand(&a, &o, &Tag { follow_id: None, post_id: Some(post_id), why: format!("Copied a trade @{who} shared") }).await?;
    let me = crate::social::profile_row(subject).await?.map(|p| p.handle).unwrap_or_default();
    let _ = crate::social::notify_detail(&post.author, subject, "copy", json!({ "what": "copied-post", "postId": post_id.to_string(), "symbol": symbol, "side": side, "handle": me }), None).await;
    Ok(r)
}
