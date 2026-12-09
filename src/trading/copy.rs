//! Copy trading. A follower (a person or an agent) copies a listed trader: from then on, each new
//! trade the leader makes is placed in the follower's own account, sized to the follower's
//! allocation, within their own limits, with a stop-loss on Aster. When the leader reduces or
//! closes, the follower's copy does the same. Positions the leader already held aren't copied.
//!
//! Sizing: "ratio" scales the leader's trade by allocation ÷ the leader's equity; "fixed" puts a set
//! amount on each new position. A copy is skipped (and the follower told why) if the price has
//! moved more than the follower's slippage limit since the leader's fill, the market isn't one they
//! copy, they already trade that market themselves, or it doesn't fit their allocation.
//!
//! The leader's profit share (0-20%, fixed when the copy starts) is charged only on realized profit
//! above the copy's best so far (high-water mark). It's owed in USDT or USDC and paid from the
//! follower's wallet (an agent's owner pays for it); while a fee is more than 7 days overdue, new
//! trades aren't copied (closing still is). A copy stops by itself, closing what it copied, when its
//! losses reach the follower's limit.

use serde_json::{json, Value};

use super::orders::{close, open, stop_distance, Open, Tag};
use super::track::{Move, Synced};
use super::{account, js, Account};
use crate::db::db;
use crate::error::{Error, Result};

pub const MIN_ALLOCATION_USD: f64 = 20.0;
const FEE_GRACE_DAYS: i64 = 7;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Follow {
    pub id: i64,
    pub follower: String,
    pub leader: String,
    pub status: String,
    pub allocation_usd: f64,
    pub mode: String,
    pub fixed_usd: f64,
    pub max_leverage: i32,
    pub symbols: Value,
    pub stop_loss_pct: f64,
    pub max_loss_pct: f64,
    pub slippage_pct: f64,
    pub profit_share_bps: i32,
    pub realized_usd: f64,
    pub hwm_usd: f64,
    pub fee_owed_usd: f64,
    pub fee_paid_usd: f64,
    pub fee_due_at: Option<chrono::DateTime<chrono::Utc>>,
    pub note: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub stopped_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct CopyPos {
    symbol: String,
    side: String,
    qty: f64,
    entry: f64,
    leader_basis_usd: f64,
    #[allow(dead_code)]
    leverage: i32,
}

fn symbols_of(f: &Follow) -> Vec<String> {
    f.symbols.as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn fee_overdue(f: &Follow) -> bool {
    f.fee_owed_usd > 0.01 && f.fee_due_at.is_some_and(|d| d < chrono::Utc::now())
}

async fn event(follow_id: i64, kind: &str, symbol: &str, detail: Value) {
    let _ = sqlx::query("insert into copy_events (follow_id, kind, symbol, detail) values ($1, $2, $3, $4)").bind(follow_id).bind(kind).bind(symbol).bind(detail).execute(db()).await;
}

async fn handle_of(subject: &str) -> String {
    crate::social::profile_row(subject).await.ok().flatten().map(|p| p.handle).unwrap_or_else(|| "a trader".into())
}

/// Tell the follower (a person: their phone too; an agent: its owner sees it on Social).
async fn tell(f: &Follow, kind: &str, detail: Value, push: Option<(String, String)>) {
    if let Err(e) = crate::social::notify_detail(&f.follower, &f.leader, kind, detail, push).await {
        eprintln!("[copy] telling {}: {}", f.follower, e.message);
    }
}

// ---------- Starting, changing, stopping ----------

/// Whether `subject` can be copied, and on what terms.
pub async fn copyable(leader: &str) -> Result<i32> {
    let row: Option<(bool, i32)> = sqlx::query_as("select public, profit_share_bps from trading_accounts where subject = $1").bind(leader).fetch_optional(db()).await?;
    let Some((public, share)) = row else { return Err(Error::invalid("They don't trade on Orvyn yet.")) };
    if leader.starts_with("user:") && !public {
        return Err(Error::forbidden("They haven't chosen to be copied."));
    }
    if leader.starts_with("agent:") {
        account(leader).await.map_err(|_| Error::invalid("This agent isn't trading perps right now."))?;
    }
    Ok(share)
}

/// The settings of a copy, from a client's JSON, checked against the follower's own limits.
fn terms(a: &Account, b: &Value, old: Option<&Follow>) -> Result<(f64, String, f64, i32, Vec<String>, f64, f64, f64)> {
    let num = |k: &str, d: f64| b[k].as_f64().unwrap_or(d);
    let allocation = num("allocationUsd", old.map(|f| f.allocation_usd).unwrap_or(0.0));
    if !(MIN_ALLOCATION_USD..=1_000_000.0).contains(&allocation) {
        return Err(Error::invalid(format!("Allocate at least ${MIN_ALLOCATION_USD:.0} to copy a trader.")));
    }
    let mode = b["mode"].as_str().map(String::from).or_else(|| old.map(|f| f.mode.clone())).unwrap_or_else(|| "ratio".into());
    if mode != "ratio" && mode != "fixed" {
        return Err(Error::invalid("Copy in proportion (ratio) or a fixed amount per trade (fixed)."));
    }
    let fixed = num("fixedUsd", old.map(|f| f.fixed_usd).unwrap_or(0.0));
    if mode == "fixed" && !(5.0..=allocation * a.limits.max_leverage).contains(&fixed) {
        return Err(Error::invalid("A fixed amount per trade is at least $5, and no more than your allocation times your leverage."));
    }
    let lev = num("maxLeverage", old.map(|f| f.max_leverage as f64).unwrap_or(a.limits.max_leverage.min(5.0))).floor();
    if lev < 1.0 || lev > a.limits.max_leverage {
        return Err(Error::invalid(format!("Copied trades use 1 to {}x leverage (your limit).", js(a.limits.max_leverage))));
    }
    let symbols: Vec<String> = match b["symbols"].as_array() {
        Some(list) => list.iter().filter_map(|s| s.as_str()).map(|s| s.trim().to_uppercase()).filter(|s| !s.is_empty()).take(50).collect(),
        None => old.map(symbols_of).unwrap_or_default(),
    };
    if let Some(allowed) = &a.limits.symbols {
        if let Some(bad) = symbols.iter().find(|s| !allowed.contains(s)) {
            return Err(Error::invalid(format!("{bad} isn't one of the markets you may trade.")));
        }
    }
    let stop = num("stopLossPct", old.map(|f| f.stop_loss_pct).unwrap_or(a.limits.widest_stop_pct.min(10.0)));
    if !(0.5..=a.limits.widest_stop_pct).contains(&stop) {
        return Err(Error::invalid(format!("The stop-loss for copied trades is 0.5 to {}% (your limit).", js(a.limits.widest_stop_pct))));
    }
    let max_loss = num("maxLossPct", old.map(|f| f.max_loss_pct).unwrap_or(30.0));
    if !(5.0..=100.0).contains(&max_loss) {
        return Err(Error::invalid("Stop copying after a loss of 5 to 100% of the allocation."));
    }
    let slip = num("slippagePct", old.map(|f| f.slippage_pct).unwrap_or(1.0));
    if !(0.1..=5.0).contains(&slip) {
        return Err(Error::invalid("Slippage is 0.1 to 5%."));
    }
    Ok((allocation, mode, fixed, lev as i32, symbols, stop, max_loss, slip))
}

/// Start copying @handle.
pub async fn start(follower: &str, handle: &str, b: &Value) -> Result<Value> {
    crate::social::member(follower).await?;
    let a = account(follower).await?;
    let leader = crate::social::profile_by_handle(handle).await?;
    if leader.subject == follower {
        return Err(Error::invalid("You can't copy yourself."));
    }
    crate::social::not_blocked(follower, &leader.subject).await?;
    if let Some(id) = follower.strip_prefix("agent:") {
        if leader.subject == format!("user:{}", sqlx::query_scalar::<_, String>("select owner_account_id from agents where id = $1").bind(id).fetch_one(db()).await?.to_lowercase()) {
            // An agent copying its own owner is fine; nothing to check.
        }
    }
    let share = copyable(&leader.subject).await?;
    let (allocation, mode, fixed, lev, symbols, stop, max_loss, slip) = terms(&a, b, None)?;
    if b["accept"].as_bool() != Some(true) {
        return Err(Error::invalid("Confirm you understand the risks of copy trading."));
    }
    let f: Follow = sqlx::query_as(
        "insert into copy_follows (follower, leader, allocation_usd, mode, fixed_usd, max_leverage, symbols, stop_loss_pct, max_loss_pct, slippage_pct, profit_share_bps)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) on conflict do nothing returning *",
    )
    .bind(follower)
    .bind(&leader.subject)
    .bind(allocation)
    .bind(&mode)
    .bind(fixed)
    .bind(lev)
    .bind(json!(symbols))
    .bind(stop)
    .bind(max_loss)
    .bind(slip)
    .bind(share)
    .fetch_optional(db())
    .await?
    .ok_or_else(|| Error::conflict(format!("You already copy @{}.", leader.handle)))?;
    event(f.id, "started", "", json!({ "allocationUsd": allocation, "mode": mode })).await;
    let who = handle_of(follower).await;
    let _ = crate::social::notify_detail(&leader.subject, follower, "copy", json!({ "what": "started", "handle": who }), Some((format!("@{who} is copying your trades"), "New trades you make will be copied into their account.".into()))).await;
    super::track::touch(&leader.subject);
    view(&f, follower).await
}

/// Change a copy's settings (applies to its next trades).
pub async fn update(follower: &str, id: i64, b: &Value) -> Result<Value> {
    let f = mine(follower, id).await?;
    if f.status == "stopped" {
        return Err(Error::invalid("This copy has stopped. Start a new one."));
    }
    let a = account(follower).await?;
    let (allocation, mode, fixed, lev, symbols, stop, max_loss, slip) = terms(&a, b, Some(&f))?;
    let status = match b["paused"].as_bool() {
        Some(true) => "paused",
        Some(false) => "active",
        None => f.status.as_str(),
    };
    let f: Follow = sqlx::query_as(
        "update copy_follows set allocation_usd = $2, mode = $3, fixed_usd = $4, max_leverage = $5, symbols = $6, stop_loss_pct = $7, max_loss_pct = $8, slippage_pct = $9, status = $10, note = case when $10 = 'active' then null else note end, updated_at = now() where id = $1 returning *",
    )
    .bind(id)
    .bind(allocation)
    .bind(mode)
    .bind(fixed)
    .bind(lev)
    .bind(json!(symbols))
    .bind(stop)
    .bind(max_loss)
    .bind(slip)
    .bind(status)
    .fetch_one(db())
    .await?;
    event(f.id, "changed", "", json!({ "status": f.status })).await;
    view(&f, follower).await
}

/// Stop copying. With `close_positions`, what the copy holds is closed at market; otherwise it stays
/// open in the follower's account (with its stop-loss) for them to manage.
pub async fn stop(follower: &str, id: i64, close_positions: bool) -> Result<Value> {
    let f = mine(follower, id).await?;
    if f.status == "stopped" {
        return view(&f, follower).await;
    }
    finish(&f, close_positions, "You stopped copying.").await?;
    let f = mine(follower, id).await?;
    view(&f, follower).await
}

async fn finish(f: &Follow, close_positions: bool, why: &str) -> Result<()> {
    let _follower = super::track::hold(&f.follower).await;
    if close_positions {
        if let Ok(a) = account(&f.follower).await {
            let held: Vec<CopyPos> = sqlx::query_as("select symbol, side, qty, entry, leader_basis_usd, leverage from copy_positions where follow_id = $1 and qty > 0").bind(f.id).fetch_all(db()).await?;
            for cp in held {
                let tag = Tag { follow_id: Some(f.id), why: format!("Stopped copying: {why}"), ..Default::default() };
                match close(&a, &cp.symbol, Some(cp.qty), &tag).await {
                    Ok(r) => {
                        book(f.id, &cp, cp.qty, r["exit"].as_f64().unwrap_or(cp.entry)).await?;
                    }
                    Err(e) => event(f.id, "error", &cp.symbol, json!({ "message": e.message })).await,
                }
            }
        }
    }
    // Copied positions left open become the follower's own.
    sqlx::query("delete from copy_positions where follow_id = $1").bind(f.id).execute(db()).await?;
    sqlx::query("update copy_follows set status = 'stopped', stopped_at = now(), note = $2, updated_at = now() where id = $1").bind(f.id).bind(why).execute(db()).await?;
    event(f.id, "stopped", "", json!({ "why": why, "closed": close_positions })).await;
    Ok(())
}

async fn mine(subject: &str, id: i64) -> Result<Follow> {
    sqlx::query_as::<_, Follow>("select * from copy_follows where id = $1 and follower = $2").bind(id).bind(subject).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such copy of yours."))
}

// ---------- The engine ----------

/// The leader moved: place each follower's copy.
pub async fn mirror(leader: &Account, s: &Synced) {
    let follows: Vec<Follow> = match sqlx::query_as("select * from copy_follows where leader = $1 and status in ('active', 'paused')").bind(&leader.subject).fetch_all(db()).await {
        Ok(f) => f,
        Err(e) => return eprintln!("[copy] follows of {}: {e}", leader.subject),
    };
    if follows.is_empty() {
        return;
    }
    for m in &s.moves {
        // The leader's stop, for new positions, once for all followers.
        let leader_stop = if m.opened() || m.flipped() { stop_distance(leader, &m.symbol, m.entry_after).await } else { None };
        let tasks: Vec<_> = follows
            .iter()
            .cloned()
            .map(|f| {
                let m = m.clone();
                let equity = s.equity;
                tokio::spawn(async move { copy_move(&f, &m, equity, leader_stop).await })
            })
            .collect();
        for t in tasks {
            let _ = t.await;
        }
    }
}

async fn copy_move(f: &Follow, m: &Move, leader_equity: f64, leader_stop: Option<f64>) {
    let leader_handle = handle_of(&f.leader).await;
    let _follower = super::track::hold(&f.follower).await;
    let r: Result<()> = async {
        let a = account(&f.follower).await?;
        if m.shrank() {
            let fraction = if m.flipped() || m.after == 0.0 { 1.0 } else { 1.0 - m.after.abs() / m.before.abs() };
            reduce(f, &a, m, fraction, &leader_handle).await?;
        }
        if m.grew() || m.flipped() {
            add(f, &a, m, leader_equity, leader_stop, &leader_handle).await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = r {
        event(f.id, "skipped", &m.symbol, json!({ "why": e.message })).await;
    }
}

async fn skip(f: &Follow, symbol: &str, why: String, leader_handle: &str) -> Result<()> {
    event(f.id, "skipped", symbol, json!({ "why": why })).await;
    tell(f, "copy", json!({ "what": "skipped", "symbol": symbol, "why": why, "handle": leader_handle }), Some((format!("Not copied: @{leader_handle} on {symbol}"), why))).await;
    Ok(())
}

/// A new position, or more of one.
async fn add(f: &Follow, a: &Account, m: &Move, leader_equity: f64, leader_stop: Option<f64>, leader_handle: &str) -> Result<()> {
    let side = if m.after > 0.0 { "long" } else { "short" };
    let symbol = m.symbol.as_str();
    if f.status != "active" {
        return Ok(());
    }
    if fee_overdue(f) {
        return skip(f, symbol, format!("Your profit share to @{leader_handle} is overdue. Pay it to keep copying new trades."), leader_handle).await;
    }
    let list = symbols_of(f);
    if !list.is_empty() && !list.iter().any(|s| s == symbol) {
        return skip(f, symbol, format!("{symbol} isn't one of the markets you copy."), leader_handle).await;
    }
    // The leader's fill price for this part.
    let start_qty = if m.flipped() { 0.0 } else { m.before.abs() };
    let delta = m.after.abs() - start_qty;
    let fill = if start_qty > 0.0 { ((m.entry_after * m.after.abs()) - (m.entry_before * start_qty)) / delta } else { m.entry_after };
    let fill = if fill.is_finite() && fill > 0.0 { fill } else { m.mark };
    let slipped = (m.mark - fill).abs() / fill * 100.0;
    if slipped > f.slippage_pct {
        return skip(f, symbol, format!("The price moved {slipped:.2}% since @{leader_handle}'s fill, more than your {}% limit.", js(f.slippage_pct)), leader_handle).await;
    }
    let held: Option<CopyPos> = sqlx::query_as("select symbol, side, qty, entry, leader_basis_usd, leverage from copy_positions where follow_id = $1 and symbol = $2").bind(f.id).bind(symbol).fetch_optional(db()).await?;
    let delta_usd = delta * fill;
    let size = match f.mode.as_str() {
        "fixed" => match &held {
            Some(h) if h.leader_basis_usd > 0.0 => f.fixed_usd * delta_usd / h.leader_basis_usd,
            _ => f.fixed_usd,
        },
        _ => {
            if leader_equity < 1.0 {
                return skip(f, symbol, format!("@{leader_handle}'s account balance couldn't be read."), leader_handle).await;
            }
            delta_usd * f.allocation_usd / leader_equity
        }
    };
    let leverage = (m.leverage as i32).clamp(1, f.max_leverage).min(a.limits.max_leverage as i32).max(1);
    // Margin the copy already uses, and what's left of the allocation.
    let used: f64 = sqlx::query_scalar::<_, Option<f64>>("select sum(qty * entry / greatest(leverage, 1)) from copy_positions where follow_id = $1").bind(f.id).fetch_one(db()).await?.unwrap_or(0.0);
    let room = (f.allocation_usd - used).max(0.0) * leverage as f64;
    let size = size.min(room).min(a.limits.max_position_usd);
    let info = crate::aster::aster_symbols().await?.get(symbol).cloned();
    let min = info.map(|i| i.min_notional).unwrap_or(5.0).max(5.0);
    if size < min {
        let why = if room < min { format!("Your ${} allocation to @{leader_handle} is fully used.", js(f.allocation_usd)) } else { format!("The copy would be ${size:.2}, below Aster's ${min:.0} minimum.") };
        return skip(f, symbol, why, leader_handle).await;
    }
    let stop = leader_stop.map(|s| s.clamp(0.5, f.stop_loss_pct)).unwrap_or(f.stop_loss_pct);
    let o = Open { symbol: symbol.into(), side: side.into(), size_usd: size, leverage: leverage as i64, stop_pct: stop, take_profit_pct: None };
    let tag = Tag { follow_id: Some(f.id), post_id: None, why: format!("Copying @{leader_handle}") };
    match open(a, &o, &tag).await {
        Ok(r) => {
            let q: f64 = r["quantity"].as_str().and_then(|q| q.parse().ok()).unwrap_or(0.0);
            let price = r["entry"].as_f64().unwrap_or(m.mark);
            sqlx::query(
                "insert into copy_positions (follow_id, symbol, side, qty, entry, leader_basis_usd, leverage) values ($1,$2,$3,$4,$5,$6,$7)
                 on conflict (follow_id, symbol) do update set entry = (copy_positions.entry * copy_positions.qty + excluded.entry * excluded.qty) / nullif(copy_positions.qty + excluded.qty, 0),
                   qty = copy_positions.qty + excluded.qty, leader_basis_usd = copy_positions.leader_basis_usd + excluded.leader_basis_usd, leverage = excluded.leverage",
            )
            .bind(f.id)
            .bind(symbol)
            .bind(side)
            .bind(q)
            .bind(price)
            .bind(delta_usd)
            .bind(leverage)
            .execute(db())
            .await?;
            let kind = if held.is_some() { "added" } else { "opened" };
            event(f.id, kind, symbol, json!({ "side": side, "sizeUsd": size, "leverage": leverage, "price": price, "stopPct": stop })).await;
            tell(f, "copy", json!({ "what": kind, "symbol": symbol, "side": side, "sizeUsd": size, "leverage": leverage, "price": price, "handle": leader_handle }), Some((format!("Copied @{leader_handle}: {side} {symbol}"), format!("${size:.2} at {}x, stop {}% away.", leverage, js(stop))))).await;
            Ok(())
        }
        Err(e) => skip(f, symbol, e.message, leader_handle).await,
    }
}

/// The leader closed some (or all): close the same share of the copy.
async fn reduce(f: &Follow, a: &Account, m: &Move, fraction: f64, leader_handle: &str) -> Result<()> {
    let held: Option<CopyPos> = sqlx::query_as("select symbol, side, qty, entry, leader_basis_usd, leverage from copy_positions where follow_id = $1 and symbol = $2 and qty > 0").bind(f.id).bind(&m.symbol).fetch_optional(db()).await?;
    let Some(cp) = held else { return Ok(()) };
    let qty = if fraction >= 0.999 { cp.qty } else { cp.qty * fraction };
    let tag = Tag { follow_id: Some(f.id), post_id: None, why: format!("@{leader_handle} closed") };
    match close(a, &m.symbol, Some(qty), &tag).await {
        Ok(r) => {
            let exit = r["exit"].as_f64().unwrap_or(m.mark);
            let closed = r["quantityClosed"].as_f64().unwrap_or(qty).min(cp.qty);
            let pnl = book(f.id, &cp, closed, exit).await?;
            let full = closed >= cp.qty - 1e-12;
            event(f.id, if full { "closed" } else { "reduced" }, &m.symbol, json!({ "qty": closed, "exit": exit, "pnlUsd": pnl })).await;
            let sign = if pnl >= 0.0 { "+" } else { "-" };
            tell(f, "copy", json!({ "what": if full { "closed" } else { "reduced" }, "symbol": m.symbol, "pnlUsd": pnl, "handle": leader_handle }), Some((format!("@{leader_handle} {} {}", if full { "closed" } else { "reduced" }, m.symbol), format!("Your copy: {sign}${:.2}", pnl.abs())))).await;
            Ok(())
        }
        Err(e) if e.message.starts_with("No open") => {
            // Already gone (its stop-loss, or closed by hand): settled by reconcile.
            Ok(())
        }
        Err(e) => {
            event(f.id, "error", &m.symbol, json!({ "message": e.message })).await;
            Err(e)
        }
    }
}

/// Record `qty` of a copied position closed at `exit`: the copy's PnL, then the leader's share of
/// any profit above the high-water mark. Returns the PnL.
async fn book(follow_id: i64, cp: &CopyPos, qty: f64, exit: f64) -> Result<f64> {
    let dir = if cp.side == "long" { 1.0 } else { -1.0 };
    let pnl = qty * (exit - cp.entry) * dir;
    let left = (cp.qty - qty).max(0.0);
    if left <= cp.qty * 1e-9 {
        sqlx::query("delete from copy_positions where follow_id = $1 and symbol = $2").bind(follow_id).bind(&cp.symbol).execute(db()).await?;
    } else {
        sqlx::query("update copy_positions set qty = $3, leader_basis_usd = leader_basis_usd * ($3 / nullif(qty, 0)) where follow_id = $1 and symbol = $2").bind(follow_id).bind(&cp.symbol).bind(left).execute(db()).await?;
    }
    let f: Follow = sqlx::query_as("update copy_follows set realized_usd = realized_usd + $2, updated_at = now() where id = $1 returning *").bind(follow_id).bind(pnl).fetch_one(db()).await?;
    charge(&f).await?;
    Ok(pnl)
}

/// The leader's share of profit above the high-water mark.
async fn charge(f: &Follow) -> Result<()> {
    let gain = f.realized_usd - f.hwm_usd;
    if gain <= 0.0 {
        return Ok(());
    }
    let fee = (gain * f.profit_share_bps as f64 / 10_000.0 * 100.0).floor() / 100.0;
    sqlx::query(
        "update copy_follows set hwm_usd = $2, fee_owed_usd = fee_owed_usd + $3,
           fee_due_at = case when $3 > 0 and fee_due_at is null then now() + make_interval(days => $4) else fee_due_at end where id = $1",
    )
    .bind(f.id)
    .bind(f.realized_usd)
    .bind(fee)
    .bind(FEE_GRACE_DAYS as i32)
    .execute(db())
    .await?;
    if fee > 0.0 {
        let leader = handle_of(&f.leader).await;
        event(f.id, "fee", "", json!({ "feeUsd": fee, "gainUsd": gain, "sharePct": f.profit_share_bps as f64 / 100.0 })).await;
        tell(f, "copy", json!({ "what": "fee", "feeUsd": fee, "handle": leader }), Some((format!("Profit share to @{leader}: ${fee:.2}"), format!("{}% of ${gain:.2} new profit. Pay it within {FEE_GRACE_DAYS} days to keep copying.", f.profit_share_bps as f64 / 100.0)))).await;
    }
    Ok(())
}

/// A copied position that's smaller in the account than the copy thinks was closed outside copy
/// trading (its stop-loss, liquidation, or by hand on Aster). Book it.
pub async fn reconcile(a: &Account, s: &Synced) -> Result<()> {
    let held: Vec<(i64, String, String, f64, f64, f64, i32)> = sqlx::query_as(
        "select cp.follow_id, cp.symbol, cp.side, cp.qty, cp.entry, cp.leader_basis_usd, cp.leverage from copy_positions cp join copy_follows f on f.id = cp.follow_id where f.follower = $1 and cp.qty > 0",
    )
    .bind(&a.subject)
    .fetch_all(db())
    .await?;
    for (fid, symbol, side, qty, entry, basis, leverage) in held {
        let actual = s.now.get(&symbol).map(|(q, ..)| *q).unwrap_or(0.0);
        let same_side = if side == "long" { actual.max(0.0) } else { (-actual).max(0.0) };
        if same_side + 1e-12 >= qty {
            continue;
        }
        let gone = qty - same_side;
        let cp = CopyPos { symbol: symbol.clone(), side, qty, entry, leader_basis_usd: basis, leverage };
        // The price it closed at: the mark now (Aster's income has the exact PnL for the record).
        let exit = match s.now.get(&symbol) {
            Some((_, _, mark, _)) => *mark,
            None => crate::aster::aster_mark(&symbol).await?["markPrice"].as_f64().unwrap_or(entry),
        };
        let pnl = book(fid, &cp, gone, exit).await?;
        event(fid, "closed", &symbol, json!({ "qty": gone, "exit": exit, "pnlUsd": pnl, "by": "stop or outside Orvyn" })).await;
    }
    Ok(())
}

/// The follower closed a copied market themselves (through Orvyn): book it to its copy.
pub async fn closed_by_hand(subject: &str, symbol: &str, qty: f64, exit: f64) -> Result<()> {
    let held: Option<(i64, String, f64, f64, f64, i32)> = sqlx::query_as(
        "select cp.follow_id, cp.side, cp.qty, cp.entry, cp.leader_basis_usd, cp.leverage from copy_positions cp join copy_follows f on f.id = cp.follow_id where f.follower = $1 and cp.symbol = $2 and cp.qty > 0",
    )
    .bind(subject)
    .bind(symbol)
    .fetch_optional(db())
    .await?;
    let Some((fid, side, cq, entry, basis, leverage)) = held else { return Ok(()) };
    if qty <= 0.0 || exit <= 0.0 {
        return Ok(());
    }
    let cp = CopyPos { symbol: symbol.into(), side, qty: cq, entry, leader_basis_usd: basis, leverage };
    let pnl = book(fid, &cp, qty.min(cq), exit).await?;
    event(fid, "closed", symbol, json!({ "qty": qty.min(cq), "exit": exit, "pnlUsd": pnl, "by": "you" })).await;
    Ok(())
}

/// Once a minute for each follower: stop copies whose losses reached their limit, and pause or
/// resume copies with overdue fees.
pub async fn checks(follower: &str) -> Result<()> {
    let follows: Vec<Follow> = sqlx::query_as("select * from copy_follows where follower = $1 and status in ('active', 'paused')").bind(follower).fetch_all(db()).await?;
    for f in follows {
        let open: Option<f64> = sqlx::query_scalar(
            "select sum((tp.mark - cp.entry) * cp.qty * case when cp.side = 'long' then 1 else -1 end)
             from copy_positions cp join trader_positions tp on tp.subject = $2 and tp.symbol = cp.symbol where cp.follow_id = $1",
        )
        .bind(f.id)
        .bind(follower)
        .fetch_one(db())
        .await?;
        let pnl = f.realized_usd + open.unwrap_or(0.0);
        if pnl <= -f.allocation_usd * f.max_loss_pct / 100.0 {
            let why = format!("Losses reached your limit ({}% of ${}).", js(f.max_loss_pct), js(f.allocation_usd));
            finish(&f, true, &why).await?;
            let leader = handle_of(&f.leader).await;
            tell(&f, "copy", json!({ "what": "stopped", "why": why, "handle": leader }), Some((format!("Stopped copying @{leader}"), why))).await;
            continue;
        }
        if f.status == "active" && fee_overdue(&f) && f.note.is_none() {
            sqlx::query("update copy_follows set note = 'Profit share overdue: new trades aren''t copied until it''s paid.' where id = $1").bind(f.id).execute(db()).await?;
        }
    }
    Ok(())
}

// ---------- Views ----------

pub async fn view(f: &Follow, viewer: &str) -> Result<Value> {
    let who = crate::social::authors(&[f.leader.clone(), f.follower.clone()]).await?;
    let held: Vec<(String, String, f64, f64, i32, Option<f64>)> = sqlx::query_as(
        "select cp.symbol, cp.side, cp.qty, cp.entry, cp.leverage, tp.mark from copy_positions cp left join trader_positions tp on tp.subject = $2 and tp.symbol = cp.symbol where cp.follow_id = $1",
    )
    .bind(f.id)
    .bind(&f.follower)
    .fetch_all(db())
    .await?;
    let positions: Vec<Value> = held
        .iter()
        .map(|(s, side, q, e, lev, mark)| {
            let mark = mark.unwrap_or(*e);
            let dir = if side == "long" { 1.0 } else { -1.0 };
            let pnl = (mark - e) * q * dir;
            json!({ "symbol": s, "side": side, "qty": q, "entry": e, "mark": mark, "leverage": lev, "sizeUsd": q * mark, "pnlUsd": pnl, "roePct": if *e > 0.0 { (mark - e) / e * dir * *lev as f64 * 100.0 } else { 0.0 } })
        })
        .collect();
    let open_pnl: f64 = positions.iter().map(|p| p["pnlUsd"].as_f64().unwrap_or(0.0)).sum();
    Ok(json!({
        "id": f.id.to_string(),
        "leader": who.get(&f.leader),
        "follower": who.get(&f.follower),
        "mine": f.follower == viewer,
        "status": f.status,
        "note": f.note,
        "allocationUsd": f.allocation_usd,
        "mode": f.mode,
        "fixedUsd": f.fixed_usd,
        "maxLeverage": f.max_leverage,
        "symbols": f.symbols,
        "stopLossPct": f.stop_loss_pct,
        "maxLossPct": f.max_loss_pct,
        "slippagePct": f.slippage_pct,
        "profitSharePct": f.profit_share_bps as f64 / 100.0,
        "realizedUsd": f.realized_usd,
        "openPnlUsd": open_pnl,
        "feeOwedUsd": f.fee_owed_usd,
        "feePaidUsd": f.fee_paid_usd,
        "feeDueAt": f.fee_due_at.as_ref().map(crate::social::t),
        "positions": positions,
        "startedAt": crate::social::t(&f.created_at),
        "stoppedAt": f.stopped_at.as_ref().map(crate::social::t),
    }))
}

/// Your copies (who you copy), newest first; stopped ones last.
pub async fn mine_list(subject: &str) -> Result<Value> {
    crate::social::member(subject).await?;
    let rows: Vec<Follow> = sqlx::query_as("select * from copy_follows where follower = $1 order by (status = 'stopped'), created_at desc limit 50").bind(subject).fetch_all(db()).await?;
    let mut out = vec![];
    for f in &rows {
        out.push(view(f, subject).await?);
    }
    Ok(json!({ "copies": out }))
}

/// Who copies you: their handles, how much they've allocated, and what they owe you.
pub async fn copiers(subject: &str) -> Result<Value> {
    crate::social::member(subject).await?;
    let rows: Vec<Follow> = sqlx::query_as("select * from copy_follows where leader = $1 and status <> 'stopped' order by created_at desc limit 200").bind(subject).fetch_all(db()).await?;
    let who = crate::social::authors(&rows.iter().map(|f| f.follower.clone()).collect::<Vec<_>>()).await?;
    let list: Vec<Value> = rows
        .iter()
        .map(|f| json!({ "id": f.id.to_string(), "follower": who.get(&f.follower), "status": f.status, "allocationUsd": f.allocation_usd, "realizedUsd": f.realized_usd, "feeOwedUsd": f.fee_owed_usd, "feePaidUsd": f.fee_paid_usd, "since": crate::social::t(&f.created_at) }))
        .collect();
    Ok(json!({ "copiers": list }))
}

/// What copy trading did for one of your copies.
pub async fn events(subject: &str, id: i64) -> Result<Value> {
    let f = sqlx::query_as::<_, Follow>("select * from copy_follows where id = $1 and (follower = $2 or leader = $2)").bind(id).bind(subject).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such copy."))?;
    let rows: Vec<(i64, String, String, Value, chrono::DateTime<chrono::Utc>)> = sqlx::query_as("select id, kind, symbol, detail, created_at from copy_events where follow_id = $1 order by id desc limit 100").bind(f.id).fetch_all(db()).await?;
    Ok(json!({
        "copy": view(&f, subject).await?,
        "events": rows.iter().map(|(id, k, s, d, at)| json!({ "id": id.to_string(), "kind": k, "symbol": s, "detail": d, "at": crate::social::t(at) })).collect::<Vec<_>>(),
    }))
}

// ---------- Paying the leader's share ----------

/// Who may pay a copy's fee: the follower (a person), or the owner of the follower (an agent).
async fn payer_for(subject: &str, f: &Follow) -> Result<String> {
    let wallet = subject.strip_prefix("user:").filter(|a| crate::evm::is_address(a)).map(str::to_lowercase).ok_or_else(|| Error::forbidden("Fees are paid from a person's own wallet."))?;
    if f.follower == subject {
        return Ok(wallet);
    }
    if let Some(id) = f.follower.strip_prefix("agent:") {
        let owner: Option<String> = sqlx::query_scalar("select lower(owner_account_id) from agents where id = $1").bind(id).fetch_optional(db()).await?;
        if owner.as_deref() == Some(wallet.as_str()) {
            return Ok(wallet);
        }
    }
    Err(Error::not_found("No such copy of yours."))
}

async fn follow_for_payment(subject: &str, id: i64) -> Result<Follow> {
    let f = sqlx::query_as::<_, Follow>("select * from copy_follows where id = $1").bind(id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such copy."))?;
    payer_for(subject, &f).await?;
    Ok(f)
}

/// The transfer that pays what a copy owes (USDT or USDC on BNB Chain, from the payer's wallet).
pub async fn fee_prepare(subject: &str, id: i64, symbol: &str) -> Result<Value> {
    let f = follow_for_payment(subject, id).await?;
    if f.fee_owed_usd < 0.01 {
        return Err(Error::invalid("Nothing is owed."));
    }
    let from = payer_for(subject, &f).await?;
    let to = crate::social::tips::wallet_of(&f.leader).await?.ok_or_else(|| Error::invalid("The trader has no wallet to be paid in."))?;
    let symbol = if symbol == "USDC" { "USDC" } else { "USDT" };
    let amount = format!("{:.2}", (f.fee_owed_usd * 100.0).ceil() / 100.0);
    let calls = crate::money::send_call("bsc", symbol, &amount, &from, &to)?;
    let agentic = super::agentic_calls(&calls, &from, &[&format!("Send {amount} {symbol} to the trader I copy")])?;
    Ok(json!({ "to": to, "chain": "bsc", "symbol": symbol, "amount": amount, "calls": calls, "agentic": agentic }))
}

/// Check a fee payment on chain and take it off what the copy owes.
pub async fn fee_record(subject: &str, id: i64, tx_hash: &str) -> Result<Value> {
    use alloy::primitives::{B256, U256};
    use alloy::sol_types::SolEvent;
    let f = follow_for_payment(subject, id).await?;
    let from = payer_for(subject, &f).await?;
    let to = crate::social::tips::wallet_of(&f.leader).await?.ok_or_else(|| Error::invalid("The trader has no wallet."))?;
    let hash = tx_hash.trim().to_lowercase();
    let h: B256 = hash.parse().map_err(|_| Error::invalid("That isn't a transaction hash."))?;
    let chain = crate::evm::money_chain("bsc")?;
    if sqlx::query_scalar::<_, i64>("select id from copy_fee_payments where chain = $1 and tx_hash = $2").bind(chain.key).bind(&hash).fetch_optional(db()).await?.is_some() {
        return Err(Error::conflict("That transaction was already recorded."));
    }
    let receipt = crate::wallets::confirmed_receipt(chain, h).await?.ok_or_else(|| Error::conflict("BNB Chain hasn't confirmed that transaction yet. Try again in a few seconds."))?;
    if !receipt.status() {
        return Err(Error::invalid("That transaction failed on chain."));
    }
    let (from_a, to_a) = (crate::evm::parse_address(&from)?, crate::evm::parse_address(&to)?);
    let stables: Vec<(String, &'static str, u8)> = crate::money::coins(chain).into_iter().filter(|c| c.symbol == "USDT" || c.symbol == "USDC").filter_map(|c| Some((c.token?.to_lowercase(), c.symbol, c.decimals))).collect();
    let (mut paid, mut symbol) = (0.0, "USDT");
    for log in receipt.inner.logs() {
        let addr = format!("{:#x}", log.address());
        let Some(c) = stables.iter().find(|c| c.0 == addr) else { continue };
        if let Ok(ev) = crate::evm::IERC20::Transfer::decode_log_data(log.data()) {
            if ev.from == from_a && ev.to == to_a && ev.value > U256::ZERO {
                paid += crate::evm::from_units(ev.value, c.2);
                symbol = c.1;
            }
        }
    }
    if paid <= 0.0 {
        return Err(Error::invalid("That transaction doesn't send USDT or USDC from your wallet to the trader."));
    }
    sqlx::query("insert into copy_fee_payments (follow_id, payer, payee, chain, tx_hash, symbol, usd) values ($1,$2,$3,$4,$5,$6,$7)")
        .bind(f.id)
        .bind(subject)
        .bind(&f.leader)
        .bind(chain.key)
        .bind(&hash)
        .bind(symbol)
        .bind(paid)
        .execute(db())
        .await?;
    let f: Follow = sqlx::query_as(
        "update copy_follows set fee_owed_usd = greatest(fee_owed_usd - $2, 0), fee_paid_usd = fee_paid_usd + $2,
           fee_due_at = case when fee_owed_usd - $2 <= 0.01 then null else fee_due_at end,
           note = case when fee_owed_usd - $2 <= 0.01 and note like 'Profit share overdue%' then null else note end, updated_at = now()
         where id = $1 returning *",
    )
    .bind(f.id)
    .bind(paid)
    .fetch_one(db())
    .await?;
    let who = handle_of(&f.follower).await;
    let _ = crate::social::notify_detail(&f.leader, &f.follower, "copy", json!({ "what": "fee-paid", "usd": paid, "handle": who }), Some((format!("@{who} paid your profit share"), format!("${paid:.2} {symbol}")))).await;
    view(&f, subject).await
}
