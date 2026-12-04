//! Placing and closing perp orders on Aster, for people and agents alike. Every position gets a
//! stop-loss on Aster when it opens (if the stop can't be placed, the position is closed again).
//! A market belongs to one owner at a time in an account: copy trading or the account itself, so a
//! copied position is never mixed with one opened by hand.

use reqwest::Method;
use serde_json::{json, Value};

use super::{js, n, Account, Kind};
use crate::aster::{aster_mark, aster_symbols, to_step, Params};
use crate::db::db;
use crate::error::{Error, Result};

/// Where an order came from: by hand (None), copy trading (a follow), a shared trade (a post).
#[derive(Debug, Clone, Default)]
pub struct Tag {
    pub follow_id: Option<i64>,
    pub post_id: Option<i64>,
    pub why: String,
}

#[derive(Debug, Clone)]
pub struct Open {
    pub symbol: String,
    /// "long" or "short"
    pub side: String,
    /// Position notional in USD (margin = size / leverage).
    pub size_usd: f64,
    pub leverage: i64,
    pub stop_pct: f64,
    pub take_profit_pct: Option<f64>,
}

fn p(pairs: &[(&str, String)]) -> Params {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

/// (wallet balance, available, equity, open positions) of an account.
pub async fn read_account(a: &Account) -> Result<(f64, f64, f64, Vec<Value>)> {
    let balances = a.signed(Method::GET, "/fapi/v3/balance", vec![]).await?;
    let positions = a.signed(Method::GET, "/fapi/v3/positionRisk", vec![]).await?;
    let usdt = balances.as_array().and_then(|b| b.iter().find(|x| x["asset"] == "USDT")).cloned().unwrap_or(json!({}));
    let open: Vec<Value> = positions.as_array().cloned().unwrap_or_default().into_iter().filter(|x| n(&x["positionAmt"]) != 0.0).collect();
    let unrealized: f64 = open.iter().map(|x| n(&x["unRealizedProfit"])).sum();
    let balance = n(&usdt["balance"]);
    Ok((balance, n(&usdt["availableBalance"]), balance + unrealized, open))
}

/// The account as people see it: money, positions (with PnL), and their stop and take-profit orders.
pub async fn account_view(a: &Account) -> Result<Value> {
    let (balance, available, equity, open) = read_account(a).await?;
    let orders = a.signed(Method::GET, "/fapi/v3/openOrders", vec![]).await.unwrap_or(json!([]));
    let copied = copied_symbols(&a.subject).await?;
    let positions: Vec<Value> = open
        .iter()
        .map(|x| {
            let qty = n(&x["positionAmt"]);
            let (entry, mark, lev) = (n(&x["entryPrice"]), n(&x["markPrice"]), n(&x["leverage"]).max(1.0));
            let sym = x["symbol"].as_str().unwrap_or("").to_string();
            let mine: Vec<&Value> = orders.as_array().map(|o| o.iter().filter(|o| o["symbol"] == sym.as_str()).collect()).unwrap_or_default();
            let price_of = |kind: &str| mine.iter().find(|o| o["type"] == kind).map(|o| n(&o["stopPrice"]));
            let notional = qty.abs() * mark;
            let pnl = n(&x["unRealizedProfit"]);
            json!({
                "symbol": sym,
                "side": if qty > 0.0 { "long" } else { "short" },
                "qty": qty.abs(),
                "entry": entry,
                "mark": mark,
                "leverage": lev,
                "notionalUsd": notional,
                "marginUsd": notional / lev,
                "pnlUsd": pnl,
                "roePct": if notional > 0.0 { pnl / (notional / lev) * 100.0 } else { 0.0 },
                "liquidation": n(&x["liquidationPrice"]),
                "stop": price_of("STOP_MARKET"),
                "takeProfit": price_of("TAKE_PROFIT_MARKET"),
                "copiedFrom": copied.iter().find(|(s, _)| *s == sym).map(|(_, h)| h.clone()),
            })
        })
        .collect();
    Ok(json!({ "balanceUsd": balance, "availableUsd": available, "equityUsd": equity, "positions": positions }))
}

/// Markets in this account held by copy trading, and whose trades they copy.
pub async fn copied_symbols(subject: &str) -> Result<Vec<(String, Option<String>)>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "select cp.symbol, f.leader from copy_positions cp join copy_follows f on f.id = cp.follow_id where f.follower = $1 and cp.qty > 0",
    )
    .bind(subject)
    .fetch_all(db())
    .await?;
    let mut out = vec![];
    for (s, leader) in rows {
        out.push((s, crate::social::profile_row(&leader).await?.map(|p| p.handle)));
    }
    Ok(out)
}

async fn trades_today(a: &Account) -> Result<i64> {
    let ours: i64 = sqlx::query_scalar("select count(*) from perp_orders where subject = $1 and ok and kind = 'open' and created_at >= now() - interval '1 day'").bind(&a.subject).fetch_one(db()).await?;
    let stack: i64 = match &a.agent_id {
        Some(id) => sqlx::query_scalar("select count(*) from trades where agent_id = $1 and plugin_id = 'aster' and ok and side in ('long', 'short') and created_at >= now() - interval '1 day'").bind(id).fetch_one(db()).await?,
        None => 0,
    };
    Ok(ours + stack)
}

async fn log_order(a: &Account, symbol: &str, side: &str, kind: &str, usd: f64, qty: &str, price: Option<f64>, leverage: Option<i64>, tag: &Tag, result: &std::result::Result<Value, String>) {
    let (ok, error) = match result {
        Ok(_) => (true, None),
        Err(e) => (false, Some(e.chars().take(500).collect::<String>())),
    };
    let _ = sqlx::query("insert into perp_orders (subject, symbol, side, kind, usd, qty, price, leverage, follow_id, post_id, ok, error) values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)")
        .bind(&a.subject)
        .bind(symbol)
        .bind(side)
        .bind(kind)
        .bind(usd)
        .bind(qty)
        .bind(price)
        .bind(leverage.map(|l| l as i32))
        .bind(tag.follow_id)
        .bind(tag.post_id)
        .bind(ok)
        .bind(error)
        .execute(db())
        .await;
    // An agent's trades also go in its own record (Track Record, its owner's history).
    if let Some(id) = &a.agent_id {
        let why = if tag.why.is_empty() { "Orvyn Social".to_string() } else { tag.why.clone() };
        let r = match result {
            Ok(v) => v.clone(),
            Err(e) => json!({ "error": e }),
        };
        let _ = crate::capabilities::record_trade(id, "aster", "aster", symbol, side, usd, "USD", leverage.map(|l| l as i32), price, &why, &r, ok).await;
    }
}

/// Open (or add to) a position at market, with a stop-loss on Aster at once.
pub async fn open(a: &Account, o: &Open, tag: &Tag) -> Result<Value> {
    let r = open_inner(a, o, tag).await;
    let logged = r.as_ref().map(Value::clone).map_err(|e| e.message.clone());
    log_order(a, &o.symbol, &o.side, "open", o.size_usd, r.as_ref().ok().and_then(|v| v["quantity"].as_str()).unwrap_or(""), r.as_ref().ok().and_then(|v| v["entry"].as_f64()), Some(o.leverage), tag, &logged).await;
    if r.is_ok() {
        super::track::touch(&a.subject);
    }
    r
}

async fn open_inner(a: &Account, o: &Open, tag: &Tag) -> Result<Value> {
    let symbol = o.symbol.trim().to_uppercase();
    let l = &a.limits;
    if o.side != "long" && o.side != "short" {
        return Err(Error::invalid("A position is long or short."));
    }
    if let Some(list) = &l.symbols {
        if !list.contains(&symbol) {
            return Err(Error::forbidden(format!("{symbol} isn't one of the allowed markets ({})", list.join(", "))));
        }
    }
    if o.leverage < 1 || o.leverage as f64 > l.max_leverage {
        return Err(Error::forbidden(format!("Leverage is 1 to {}x here.", js(l.max_leverage))));
    }
    if !(o.stop_pct > 0.0) || o.stop_pct > l.widest_stop_pct {
        return Err(Error::forbidden(format!("Every position needs a stop-loss, at most {}% from entry.", js(l.widest_stop_pct))));
    }
    if !(o.size_usd > 0.0) {
        return Err(Error::invalid("Enter a size."));
    }
    if trades_today(a).await? as f64 >= l.max_trades_per_day {
        return Err(Error::forbidden(format!("The limit of {} trades a day is reached.", js(l.max_trades_per_day))));
    }
    // One owner per market: copy trading, or the account itself.
    let held_by: Option<(i64, String)> = sqlx::query_as(
        "select f.id, f.leader from copy_positions cp join copy_follows f on f.id = cp.follow_id where f.follower = $1 and cp.symbol = $2 and cp.qty > 0 limit 1",
    )
    .bind(&a.subject)
    .bind(&symbol)
    .fetch_optional(db())
    .await?;
    match (&held_by, tag.follow_id) {
        (Some((_, leader)), None) => {
            let who = crate::social::profile_row(leader).await?.map(|p| format!("@{}", p.handle)).unwrap_or_else(|| "a trader".into());
            return Err(Error::conflict(format!("Your {symbol} position is copied from {who}. Close it there, or stop copying, to trade it yourself.")));
        }
        (Some((fid, _)), Some(me)) if *fid != me => return Err(Error::conflict(format!("{symbol} is already copied from another trader."))),
        _ => {}
    }
    let info = aster_symbols().await?.get(&symbol).cloned().filter(|i| i.status == "TRADING").ok_or_else(|| Error::invalid(format!("{symbol} isn't trading on Aster.")))?;
    let mark = aster_mark(&symbol).await?["markPrice"].as_f64().unwrap_or(0.0);
    if mark <= 0.0 {
        return Err(Error::unavailable("No price for that market right now."));
    }
    let (_, available, _, positions) = read_account(a).await?;
    let existing = positions.iter().find(|x| x["symbol"] == symbol.as_str()).cloned();
    if tag.follow_id.is_some() && held_by.is_none() && existing.is_some() {
        return Err(Error::conflict(format!("you already hold {symbol} yourself")));
    }
    let existing_qty = existing.as_ref().map(|e| n(&e["positionAmt"])).unwrap_or(0.0);
    if existing_qty != 0.0 && (existing_qty > 0.0) != (o.side == "long") {
        return Err(Error::conflict("Close the opposite position first."));
    }
    let existing_usd = existing_qty.abs() * mark;
    if existing_usd + o.size_usd > l.max_position_usd + 0.01 {
        return Err(Error::forbidden(format!("At most ${} per market (${existing_usd:.2} is open).", js(l.max_position_usd))));
    }
    let margin = o.size_usd / o.leverage as f64;
    if margin > available {
        return Err(Error::invalid(format!("Needs ${margin:.2} margin; ${available:.2} is free.")));
    }
    let quantity = to_step(o.size_usd / mark, info.step_size);
    let q: f64 = quantity.parse().unwrap_or(0.0);
    if q < info.min_qty || q * mark < info.min_notional {
        return Err(Error::invalid(format!("Below Aster's minimum order (${}).", js(info.min_notional.max(info.min_qty * mark)))));
    }
    a.signed(Method::POST, "/fapi/v3/leverage", p(&[("symbol", symbol.clone()), ("leverage", o.leverage.to_string())])).await?;
    let (side_s, exit) = if o.side == "long" { ("BUY", "SELL") } else { ("SELL", "BUY") };
    let order = a.signed(Method::POST, "/fapi/v3/order", p(&[("symbol", symbol.clone()), ("side", side_s.into()), ("type", "MARKET".into()), ("quantity", quantity.clone()), ("newOrderRespType", "RESULT".into())])).await?;
    let fill = Some(n(&order["avgPrice"])).filter(|e| *e > 0.0).unwrap_or(mark);
    let executed = order["executedQty"].as_str().filter(|q| !q.is_empty() && *q != "0").map(String::from).unwrap_or_else(|| quantity.clone());
    // The stop (and take-profit) cover the whole position, so they're set from its average entry.
    let entry = if existing_qty != 0.0 {
        let e0 = existing.as_ref().map(|e| n(&e["entryPrice"])).unwrap_or(fill);
        let q1: f64 = executed.parse().unwrap_or(q);
        (e0 * existing_qty.abs() + fill * q1) / (existing_qty.abs() + q1)
    } else {
        fill
    };
    if existing_qty != 0.0 {
        let _ = a.signed(Method::DELETE, "/fapi/v3/allOpenOrders", p(&[("symbol", symbol.clone())])).await;
    }
    let dir = if o.side == "long" { -1.0 } else { 1.0 };
    let stop_price = to_step(entry * (1.0 + dir * o.stop_pct / 100.0), info.tick_size);
    let stop = a
        .signed(Method::POST, "/fapi/v3/order", p(&[("symbol", symbol.clone()), ("side", exit.into()), ("type", "STOP_MARKET".into()), ("stopPrice", stop_price.clone()), ("closePosition", "true".into()), ("workingType", "MARK_PRICE".into())]))
        .await;
    if let Err(e) = stop {
        // No stop, no position.
        let all = to_step(existing_qty.abs() + executed.parse::<f64>().unwrap_or(q), info.step_size);
        let _ = a.signed(Method::POST, "/fapi/v3/order", p(&[("symbol", symbol.clone()), ("side", exit.into()), ("type", "MARKET".into()), ("quantity", all), ("reduceOnly", "true".into())])).await;
        return Err(Error::internal(format!("the stop-loss couldn't be placed, so the position was closed: {}", e.message)));
    }
    let mut take_profit: Option<String> = None;
    if let Some(tp) = o.take_profit_pct.filter(|t| *t > 0.0) {
        let price = to_step(entry * (1.0 - dir * tp / 100.0), info.tick_size);
        if a.signed(Method::POST, "/fapi/v3/order", p(&[("symbol", symbol.clone()), ("side", exit.into()), ("type", "TAKE_PROFIT_MARKET".into()), ("stopPrice", price.clone()), ("closePosition", "true".into()), ("workingType", "MARK_PRICE".into())])).await.is_ok() {
            take_profit = Some(price);
        }
    }
    Ok(json!({ "orderId": order["orderId"], "symbol": symbol, "side": o.side, "quantity": executed, "entry": fill, "averageEntry": entry, "leverage": o.leverage, "stopPrice": stop_price, "takeProfit": take_profit }))
}

/// Close `qty` of a position (all of it when None) at market. Returns what closed, at what price.
pub async fn close(a: &Account, symbol: &str, qty: Option<f64>, tag: &Tag) -> Result<Value> {
    let symbol = symbol.trim().to_uppercase();
    let r = close_inner(a, &symbol, qty).await;
    let logged = r.as_ref().map(Value::clone).map_err(|e| e.message.clone());
    let (usd, q, price, side) = match &r {
        Ok(v) => (v["closedUsd"].as_f64().unwrap_or(0.0), v["quantity"].as_str().unwrap_or("").to_string(), v["exit"].as_f64(), if v["full"].as_bool() == Some(true) { "close" } else { "reduce" }),
        Err(_) => (0.0, String::new(), None, "close"),
    };
    log_order(a, &symbol, side, side, usd, &q, price, None, tag, &logged).await;
    if let Ok(v) = &r {
        super::track::touch(&a.subject);
        // Closing a copied position by hand settles it with copy trading too.
        if tag.follow_id.is_none() {
            super::copy::closed_by_hand(&a.subject, &symbol, v["quantityClosed"].as_f64().unwrap_or(0.0), v["exit"].as_f64().unwrap_or(0.0)).await?;
        }
    }
    r
}

async fn close_inner(a: &Account, symbol: &str, qty: Option<f64>) -> Result<Value> {
    let (_, _, _, positions) = read_account(a).await?;
    let Some(pos) = positions.iter().find(|x| x["symbol"] == symbol).cloned() else {
        return Err(Error::not_found(format!("No open {symbol} position.")));
    };
    let amt = n(&pos["positionAmt"]);
    let info = aster_symbols().await?.get(symbol).cloned().ok_or_else(|| Error::invalid(format!("{symbol} isn't on Aster.")))?;
    let want = qty.map(|q| q.min(amt.abs())).unwrap_or(amt.abs());
    let full = want >= amt.abs() - info.step_size / 2.0;
    let quantity = if full { to_step(amt.abs() + info.step_size / 10.0, info.step_size) } else { to_step(want, info.step_size) };
    let qn: f64 = quantity.parse().unwrap_or(0.0);
    if qn <= 0.0 {
        return Err(Error::invalid("Nothing to close (below the market's step)."));
    }
    let order = a
        .signed(Method::POST, "/fapi/v3/order", p(&[("symbol", symbol.into()), ("side", if amt > 0.0 { "SELL" } else { "BUY" }.into()), ("type", "MARKET".into()), ("quantity", quantity.clone()), ("reduceOnly", "true".into()), ("newOrderRespType", "RESULT".into())]))
        .await?;
    if full {
        let _ = a.signed(Method::DELETE, "/fapi/v3/allOpenOrders", p(&[("symbol", symbol.into())])).await;
    }
    let mark = n(&pos["markPrice"]);
    let exit = Some(n(&order["avgPrice"])).filter(|e| *e > 0.0).unwrap_or(mark);
    let entry = n(&pos["entryPrice"]);
    let dir = if amt > 0.0 { 1.0 } else { -1.0 };
    let closed = qn.min(amt.abs());
    Ok(json!({
        "orderId": order["orderId"],
        "symbol": symbol,
        "side": if amt > 0.0 { "long" } else { "short" },
        "quantity": quantity,
        "quantityClosed": closed,
        "full": full,
        "entry": entry,
        "exit": exit,
        "closedUsd": closed * exit,
        "pnlUsd": closed * (exit - entry) * dir,
    }))
}

/// Move a position's stop-loss (and take-profit): replace its orders on Aster.
pub async fn protect(a: &Account, symbol: &str, stop_pct: f64, take_profit_pct: Option<f64>) -> Result<Value> {
    let symbol = symbol.trim().to_uppercase();
    if !(stop_pct > 0.0) || stop_pct > a.limits.widest_stop_pct {
        return Err(Error::forbidden(format!("A stop-loss is at most {}% from entry.", js(a.limits.widest_stop_pct))));
    }
    let (_, _, _, positions) = read_account(a).await?;
    let pos = positions.iter().find(|x| x["symbol"] == symbol.as_str()).cloned().ok_or_else(|| Error::not_found(format!("No open {symbol} position.")))?;
    let info = aster_symbols().await?.get(&symbol).cloned().ok_or_else(|| Error::invalid("unknown market"))?;
    let amt = n(&pos["positionAmt"]);
    let entry = n(&pos["entryPrice"]);
    let (exit, dir) = if amt > 0.0 { ("SELL", -1.0) } else { ("BUY", 1.0) };
    let stop_price = to_step(entry * (1.0 + dir * stop_pct / 100.0), info.tick_size);
    // The new stop first, then the old orders go: the position is never left without one.
    let placed = a
        .signed(Method::POST, "/fapi/v3/order", p(&[("symbol", symbol.clone()), ("side", exit.into()), ("type", "STOP_MARKET".into()), ("stopPrice", stop_price.clone()), ("closePosition", "true".into()), ("workingType", "MARK_PRICE".into())]))
        .await?;
    let orders = a.signed(Method::GET, "/fapi/v3/openOrders", p(&[("symbol", symbol.clone())])).await.unwrap_or(json!([]));
    for o in orders.as_array().cloned().unwrap_or_default() {
        if o["orderId"] != placed["orderId"] && (o["type"] == "STOP_MARKET" || (take_profit_pct.is_some() && o["type"] == "TAKE_PROFIT_MARKET")) {
            let _ = a.signed(Method::DELETE, "/fapi/v3/order", p(&[("symbol", symbol.clone()), ("orderId", js(n(&o["orderId"])))])).await;
        }
    }
    let mut take_profit = None;
    if let Some(tp) = take_profit_pct.filter(|t| *t > 0.0) {
        let price = to_step(entry * (1.0 - dir * tp / 100.0), info.tick_size);
        if a.signed(Method::POST, "/fapi/v3/order", p(&[("symbol", symbol.clone()), ("side", exit.into()), ("type", "TAKE_PROFIT_MARKET".into()), ("stopPrice", price.clone()), ("closePosition", "true".into()), ("workingType", "MARK_PRICE".into())])).await.is_ok() {
            take_profit = Some(price);
        }
    }
    Ok(json!({ "symbol": symbol, "stopPrice": stop_price, "takeProfit": take_profit }))
}

/// Orders by hand (the API, a shared trade): the account's lock is held while they go through, so
/// they never overlap a look at the account or copy trading in it.
pub async fn open_by_hand(a: &Account, o: &Open, tag: &Tag) -> Result<Value> {
    let _g = super::track::hold(&a.subject).await;
    open(a, o, tag).await
}

pub async fn close_by_hand(a: &Account, symbol: &str, qty: Option<f64>) -> Result<Value> {
    let _g = super::track::hold(&a.subject).await;
    close(a, symbol, qty, &Tag::default()).await
}

pub async fn protect_by_hand(a: &Account, symbol: &str, stop_pct: f64, take_profit_pct: Option<f64>) -> Result<Value> {
    let _g = super::track::hold(&a.subject).await;
    protect(a, symbol, stop_pct, take_profit_pct).await
}

/// The leader's stop on a market, as a distance from `entry` (%), if they have one.
pub async fn stop_distance(a: &Account, symbol: &str, entry: f64) -> Option<f64> {
    let orders = a.signed(Method::GET, "/fapi/v3/openOrders", p(&[("symbol", symbol.into())])).await.ok()?;
    let stop = orders.as_array()?.iter().find(|o| o["type"] == "STOP_MARKET").map(|o| n(&o["stopPrice"]))?;
    (entry > 0.0 && stop > 0.0).then(|| (entry - stop).abs() / entry * 100.0)
}

impl Kind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::Person => "person",
            Kind::Agent => "agent",
        }
    }
}
