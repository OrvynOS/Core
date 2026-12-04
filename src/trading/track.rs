//! Keeping up with trading accounts. Each pass reads an account's positions from Aster and compares
//! them with what Orvyn saw last: the differences are its trades (made here, by its agent, or on
//! Aster directly). They become its record (perp_positions), and, for traders with copiers, the
//! trades copy trading places for them. Realized PnL, funding and fees come from Aster's income
//! history; equity is kept once a day as the base for returns.
//!
//! Traders being copied are watched live: an Aster user data stream (one websocket per trader)
//! reports each fill, and the account is checked at once. They're also checked every 30 seconds in
//! case a stream drops, and every other account about once a minute. An account is never checked
//! twice at the same time (a difference is acted on once).

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Value};

use super::{account, n, Account};
use crate::db::db;
use crate::error::Result;

/// A change in one market: signed quantities (long > 0) before and after.
#[derive(Debug, Clone)]
pub struct Move {
    pub symbol: String,
    pub before: f64,
    pub after: f64,
    pub entry_before: f64,
    pub entry_after: f64,
    pub mark: f64,
    pub leverage: i64,
}

impl Move {
    pub fn opened(&self) -> bool {
        self.before == 0.0 && self.after != 0.0
    }
    pub fn flipped(&self) -> bool {
        self.before != 0.0 && self.after != 0.0 && (self.before > 0.0) != (self.after > 0.0)
    }
    pub fn grew(&self) -> bool {
        !self.flipped() && self.after.abs() > self.before.abs()
    }
    pub fn shrank(&self) -> bool {
        self.flipped() || self.after.abs() < self.before.abs()
    }
}

/// What a pass saw.
#[derive(Debug, Clone, Default)]
pub struct Synced {
    pub moves: Vec<Move>,
    pub equity: f64,
    pub available: f64,
    /// Every open position now: symbol → (signed qty, entry, mark, leverage).
    pub now: HashMap<String, (f64, f64, f64, i64)>,
}

/// One lock per account: a look at it, copy trades into it, and orders by hand never overlap (a
/// copy closed by its stop and by copy trading at once would be counted twice). Nothing holds two
/// locks at a time, so two traders copying each other can't deadlock.
static LOCKS: LazyLock<Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);
static TOUCHED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static WAKE: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

/// Look at this account soon (it just traded through Orvyn).
pub fn touch(subject: &str) {
    TOUCHED.lock().unwrap().insert(subject.to_string());
    WAKE.notify_one();
}

fn lock_for(subject: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    LOCKS.lock().unwrap().entry(subject.to_string()).or_default().clone()
}

/// Wait for an account's lock (copy trading into it, an order by hand).
pub async fn hold(subject: &str) -> tokio::sync::OwnedMutexGuard<()> {
    lock_for(subject).lock_owned().await
}

/// One pass over an account: its moves become its record and, if it's copied, copy trades.
/// None if the account is busy (another look, or an order going through).
pub async fn run(subject: &str) -> Result<Option<Synced>> {
    let Ok(guard) = lock_for(subject).try_lock_owned() else { return Ok(None) };
    let a = account(subject).await?;
    let synced = sync(&a).await?;
    // Copies this account holds that its positions no longer cover (a stop, a liquidation, a close
    // on Aster): settled on every look, moves or not.
    super::copy::reconcile(&a, &synced).await?;
    // The moves are saved: acting on them (in followers' accounts) happens outside this lock.
    drop(guard);
    if !synced.moves.is_empty() {
        super::copy::mirror(&a, &synced).await;
        for m in &synced.moves {
            if let Err(e) = super::posts::moved(&a, m).await {
                eprintln!("[trading] post for {subject}: {}", e.message);
            }
        }
    }
    Ok(Some(synced))
}

/// Read the account, store what's open, and work out the moves since last time.
pub async fn sync(a: &Account) -> Result<Synced> {
    let positions = a.signed(Method::GET, "/fapi/v3/positionRisk", vec![]).await?;
    let balances = a.signed(Method::GET, "/fapi/v3/balance", vec![]).await?;
    let usdt = balances.as_array().and_then(|b| b.iter().find(|x| x["asset"] == "USDT")).cloned().unwrap_or(json!({}));
    let mut now: HashMap<String, (f64, f64, f64, i64)> = HashMap::new();
    let mut unrealized = 0.0;
    for x in positions.as_array().cloned().unwrap_or_default() {
        let q = n(&x["positionAmt"]);
        if q == 0.0 {
            continue;
        }
        unrealized += n(&x["unRealizedProfit"]);
        now.insert(x["symbol"].as_str().unwrap_or("").to_string(), (q, n(&x["entryPrice"]), n(&x["markPrice"]), n(&x["leverage"]).max(1.0) as i64));
    }
    let equity = n(&usdt["balance"]) + unrealized;
    let available = n(&usdt["availableBalance"]);
    let before: Vec<(String, f64, f64)> = sqlx::query_as("select symbol, qty, entry from trader_positions where subject = $1").bind(&a.subject).fetch_all(db()).await?;
    let first_look: Option<Option<chrono::DateTime<chrono::Utc>>> = sqlx::query_scalar("select checked_at from trading_accounts where subject = $1").bind(&a.subject).fetch_optional(db()).await?;
    let first_look = first_look.flatten().is_none();
    let was: HashMap<String, (f64, f64)> = before.into_iter().map(|(s, q, e)| (s, (q, e))).collect();
    let mut moves = vec![];
    let symbols: HashSet<&String> = was.keys().chain(now.keys()).collect();
    for s in symbols {
        let (b, eb) = was.get(s).copied().unwrap_or((0.0, 0.0));
        let (a_, ea, mark, lev) = now.get(s).copied().unwrap_or((0.0, 0.0, 0.0, 1));
        // A tiny difference is rounding, not a trade.
        if (a_ - b).abs() <= 1e-9 * b.abs().max(a_.abs()).max(1.0) {
            continue;
        }
        let mark = if mark > 0.0 { mark } else { crate::aster::aster_mark(s).await.ok().and_then(|m| m["markPrice"].as_f64()).unwrap_or(eb) };
        moves.push(Move { symbol: s.clone(), before: b, after: a_, entry_before: eb, entry_after: ea, mark, leverage: lev });
    }
    for (s, (q, e, mark, lev)) in &now {
        let unreal = (mark - e) * q;
        sqlx::query(
            "insert into trader_positions (subject, symbol, qty, entry, leverage, mark, unrealized, updated_at) values ($1,$2,$3,$4,$5,$6,$7, now())
             on conflict (subject, symbol) do update set qty = excluded.qty, entry = excluded.entry, leverage = excluded.leverage, mark = excluded.mark, unrealized = excluded.unrealized, updated_at = now()",
        )
        .bind(&a.subject)
        .bind(s)
        .bind(q)
        .bind(e)
        .bind(*lev as i32)
        .bind(mark)
        .bind(unreal)
        .execute(db())
        .await?;
    }
    let open: Vec<String> = now.keys().cloned().collect();
    sqlx::query("delete from trader_positions where subject = $1 and not (symbol = any($2))").bind(&a.subject).bind(&open).execute(db()).await?;
    sqlx::query("update trading_accounts set equity_usd = $2, available_usd = $3, checked_at = now() where subject = $1").bind(&a.subject).bind(equity).bind(available).execute(db()).await?;
    sqlx::query("insert into perp_equity (subject, day, equity) values ($1, current_date, $2) on conflict (subject, day) do update set equity = excluded.equity").bind(&a.subject).bind(equity).execute(db()).await?;
    history(&a.subject, &moves).await?;
    // The first look at an account finds what it already held: that's its starting point, not
    // new trades to copy.
    let moves = if first_look { vec![] } else { moves };
    Ok(Synced { moves, equity, available, now })
}

/// Moves become the account's record: a position opens, grows, and closes.
async fn history(subject: &str, moves: &[Move]) -> Result<()> {
    for m in moves {
        let close = m.after == 0.0 || m.flipped();
        if close {
            sqlx::query("update perp_positions set closed_at = now(), exit = $3 where subject = $1 and symbol = $2 and closed_at is null").bind(subject).bind(&m.symbol).bind(m.mark).execute(db()).await?;
        }
        if m.after != 0.0 && (m.before == 0.0 || m.flipped()) {
            sqlx::query("insert into perp_positions (subject, symbol, side, qty_max, entry, leverage) values ($1,$2,$3,$4,$5,$6) on conflict do nothing")
                .bind(subject)
                .bind(&m.symbol)
                .bind(if m.after > 0.0 { "long" } else { "short" })
                .bind(m.after.abs())
                .bind(m.entry_after)
                .bind(m.leverage as i32)
                .execute(db())
                .await?;
        } else if m.grew() {
            sqlx::query("update perp_positions set qty_max = greatest(qty_max, $3), entry = $4, leverage = $5 where subject = $1 and symbol = $2 and closed_at is null")
                .bind(subject)
                .bind(&m.symbol)
                .bind(m.after.abs())
                .bind(m.entry_after)
                .bind(m.leverage as i32)
                .execute(db())
                .await?;
        }
    }
    Ok(())
}

/// New income from Aster (realized PnL, funding, fees), then each closed position's realized PnL.
pub async fn income(a: &Account) -> Result<()> {
    let cursor: i64 = sqlx::query_scalar("select income_cursor from trading_accounts where subject = $1").bind(&a.subject).fetch_one(db()).await?;
    // The first time: the last 90 days.
    let start = if cursor > 0 { cursor + 1 } else { chrono::Utc::now().timestamp_millis() - 90 * 86_400_000 };
    let rows = a.signed(Method::GET, "/fapi/v3/income", vec![("startTime".into(), start.to_string()), ("limit".into(), "1000".into())]).await?;
    let mut last = cursor;
    for r in rows.as_array().cloned().unwrap_or_default() {
        let time = r["time"].as_i64().unwrap_or(0);
        let id = r["tranId"].as_i64().map(|v| v.to_string()).or_else(|| r["tranId"].as_str().map(String::from)).unwrap_or_else(|| format!("{time}-{}", r["incomeType"]));
        let at = chrono::DateTime::from_timestamp_millis(time).unwrap_or_else(chrono::Utc::now);
        sqlx::query("insert into perp_income (subject, tran_id, symbol, kind, amount, at) values ($1,$2,$3,$4,$5,$6) on conflict do nothing")
            .bind(&a.subject)
            .bind(&id)
            .bind(r["symbol"].as_str().unwrap_or(""))
            .bind(r["incomeType"].as_str().unwrap_or(""))
            .bind(n(&r["income"]))
            .bind(at)
            .execute(db())
            .await?;
        last = last.max(time);
    }
    if last > cursor {
        sqlx::query("update trading_accounts set income_cursor = $2 where subject = $1").bind(&a.subject).bind(last).execute(db()).await?;
    }
    // Closed positions, once Aster has booked them: realized PnL and fees between open and close.
    sqlx::query(
        "update perp_positions p set realized_usd = coalesce((
            select sum(i.amount) from perp_income i
            where i.subject = p.subject and i.symbol = p.symbol and i.kind in ('REALIZED_PNL', 'COMMISSION')
              and i.at >= p.opened_at - interval '5 seconds' and i.at <= p.closed_at + interval '60 seconds'), 0)
         where p.subject = $1 and p.closed_at is not null and p.realized_usd is null and p.closed_at < now() - interval '90 seconds'",
    )
    .bind(&a.subject)
    .execute(db())
    .await?;
    Ok(())
}

/// A trader's numbers: PnL (7 and 30 days, all time), 30-day return, win rate, worst drawdown,
/// trades, copiers, and the daily PnL curve.
pub async fn stats(subject: &str) -> Result<()> {
    let sum = |days: Option<i32>| async move {
        let v: Option<f64> = sqlx::query_scalar(
            "select sum(amount) from perp_income where subject = $1 and kind in ('REALIZED_PNL', 'FUNDING_FEE', 'COMMISSION') and ($2::int is null or at >= now() - make_interval(days => $2))",
        )
        .bind(subject)
        .bind(days)
        .fetch_one(db())
        .await?;
        Ok::<f64, crate::error::Error>(v.unwrap_or(0.0))
    };
    let unrealized: f64 = sqlx::query_scalar::<_, Option<f64>>("select sum(unrealized) from trader_positions where subject = $1").bind(subject).fetch_one(db()).await?.unwrap_or(0.0);
    let (p7, p30, pall) = (sum(Some(7)).await? + unrealized, sum(Some(30)).await? + unrealized, sum(None).await? + unrealized);
    let equity: f64 = sqlx::query_scalar::<_, Option<f64>>("select equity_usd from trading_accounts where subject = $1").bind(subject).fetch_one(db()).await?.unwrap_or(0.0);
    let base: Option<f64> = sqlx::query_scalar("select equity from perp_equity where subject = $1 and day >= current_date - 30 order by day limit 1").bind(subject).fetch_optional(db()).await?;
    let base = base.unwrap_or(equity - p30);
    let roi = (base >= 10.0).then(|| p30 / base * 100.0);
    let (wins, closed): (Option<i64>, i64) = sqlx::query_as("select count(*) filter (where realized_usd > 0), count(*) from perp_positions where subject = $1 and realized_usd is not null and closed_at >= now() - interval '90 days'").bind(subject).fetch_one(db()).await?;
    let win_rate = (closed > 0).then(|| wins.unwrap_or(0) as f64 / closed as f64 * 100.0);
    let trades: i64 = sqlx::query_scalar("select count(*) from perp_positions where subject = $1 and opened_at >= now() - interval '30 days'").bind(subject).fetch_one(db()).await?;
    let days: Vec<(chrono::NaiveDate, f64)> = sqlx::query_as(
        "select d::date, coalesce((select sum(amount) from perp_income where subject = $1 and kind in ('REALIZED_PNL', 'FUNDING_FEE', 'COMMISSION') and at < d + interval '1 day' and at >= current_date - 30), 0)
         from generate_series(current_date - 29, current_date, interval '1 day') d",
    )
    .bind(subject)
    .fetch_all(db())
    .await?;
    let mut peak = base.max(1.0);
    let mut worst: f64 = 0.0;
    let mut curve = vec![];
    for (i, (d, cum)) in days.iter().enumerate() {
        let cum = if i + 1 == days.len() { cum + unrealized } else { *cum };
        let v = base + cum;
        peak = peak.max(v);
        if peak > 0.0 {
            worst = worst.max((peak - v) / peak * 100.0);
        }
        curve.push(json!({ "day": d.to_string(), "pnl": (cum * 100.0).round() / 100.0 }));
    }
    let (followers, copying): (i64, Option<f64>) = sqlx::query_as("select count(*), sum(allocation_usd) from copy_follows where leader = $1 and status <> 'stopped'").bind(subject).fetch_one(db()).await?;
    sqlx::query(
        "insert into trader_stats (subject, pnl_7d, pnl_30d, pnl_all, roi_30d, win_rate, max_drawdown, trades_30d, closed_90d, followers, copying_usd, curve, updated_at)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12, now())
         on conflict (subject) do update set pnl_7d = excluded.pnl_7d, pnl_30d = excluded.pnl_30d, pnl_all = excluded.pnl_all, roi_30d = excluded.roi_30d, win_rate = excluded.win_rate,
           max_drawdown = excluded.max_drawdown, trades_30d = excluded.trades_30d, closed_90d = excluded.closed_90d, followers = excluded.followers, copying_usd = excluded.copying_usd, curve = excluded.curve, updated_at = now()",
    )
    .bind(subject)
    .bind(p7)
    .bind(p30)
    .bind(pall)
    .bind(roi)
    .bind(win_rate)
    .bind((base >= 10.0).then_some(worst))
    .bind(trades as i32)
    .bind(closed as i32)
    .bind(followers as i32)
    .bind(copying.unwrap_or(0.0))
    .bind(json!(curve))
    .execute(db())
    .await?;
    Ok(())
}

/// Traders with copiers (checked every few seconds).
async fn leaders() -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("select distinct leader from copy_follows where status in ('active', 'paused')").fetch_all(db()).await?)
}

/// Accounts that just moved (a stream event, or an order through Orvyn), and with `all` every
/// copied trader.
async fn fast_pass(all: bool) {
    let mut due: HashSet<String> = std::mem::take(&mut *TOUCHED.lock().unwrap());
    if all {
        match leaders().await {
            Ok(l) => due.extend(l),
            Err(e) => eprintln!("[trading] leaders: {}", e.message),
        }
    }
    let tasks: Vec<_> = due.into_iter().map(|s| tokio::spawn(async move { (s.clone(), run(&s).await) })).collect();
    for t in tasks {
        if let Ok((s, Err(e))) = t.await {
            note_failure(&s, &e.message);
        }
    }
}

/// Every account, about once a minute (oldest first): positions, income, stats, and copy checks.
async fn slow_pass() {
    let due: Vec<String> = match sqlx::query_scalar(
        "select subject from trading_accounts where (api_wallet is not null and approved_until > (extract(epoch from now()) * 1000)::bigint) or subject like 'agent:%'
         order by checked_at nulls first limit 120",
    )
    .fetch_all(db())
    .await
    {
        Ok(d) => d,
        Err(e) => return eprintln!("[trading] accounts: {e}"),
    };
    for chunk in due.chunks(8) {
        let tasks: Vec<_> = chunk
            .iter()
            .cloned()
            .map(|s| {
                tokio::spawn(async move {
                    let r: Result<()> = async {
                        run(&s).await?;
                        let a = account(&s).await?;
                        income(&a).await?;
                        stats(&s).await?;
                        super::copy::checks(&s).await?;
                        Ok(())
                    }
                    .await;
                    (s, r)
                })
            })
            .collect();
        for t in tasks {
            if let Ok((s, Err(e))) = t.await {
                note_failure(&s, &e.message);
            }
        }
    }
}

fn note_failure(subject: &str, message: &str) {
    // An account that isn't ready (Perps off, approval ended) is just skipped; anything else is logged.
    if !message.contains("Set up trading") && !message.contains("Perps capability is off") && !message.contains("approval has ended") {
        eprintln!("[trading] {subject}: {message}");
    }
    let s = subject.to_string();
    tokio::spawn(async move {
        let _ = sqlx::query("update trading_accounts set checked_at = now() where subject = $1").bind(s).execute(db()).await;
    });
}

// ---------- Live: Aster user data streams for copied traders ----------

static STREAMS: LazyLock<Mutex<HashMap<String, tokio::task::AbortHandle>>> = LazyLock::new(Default::default);

fn ws_base() -> String {
    if let Ok(u) = std::env::var("ASTER_WS_URL") {
        return u.trim_end_matches('/').to_string();
    }
    let api = crate::env::env().aster_api_url.clone();
    if api.contains("fapi.asterdex.com") { "wss://fstream.asterdex.com/ws".into() } else { api.replace("https://", "wss://").replace("http://", "ws://").trim_end_matches('/').to_string() + "/ws" }
}

/// One copied trader's stream: a listen key, the websocket, a keep-alive every 30 minutes. Each
/// account or order update wakes the copy engine for them.
async fn stream_once(subject: &str) -> Result<()> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let a = account(subject).await?;
    let key = a.signed(Method::POST, "/fapi/v3/listenKey", vec![]).await?;
    let key = key["listenKey"].as_str().filter(|k| !k.is_empty()).ok_or_else(|| crate::error::Error::internal("Aster gave no listen key"))?.to_string();
    let _ = rustls::crypto::ring::default_provider().install_default();
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("{}/{key}", ws_base()).into_client_request().map_err(|e| crate::error::Error::internal(format!("Aster stream: {e}")))?;
    if let Some(s) = crate::aster::relay_secret() {
        req.headers_mut().insert("x-orvyn-relay", s.parse().map_err(|_| crate::error::Error::internal("bad relay secret"))?);
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.map_err(|e| crate::error::Error::internal(format!("Aster stream: {e}")))?;
    // Anything missed while it was down.
    touch(subject);
    let mut keep = tokio::time::interval(Duration::from_secs(30 * 60));
    keep.tick().await;
    loop {
        tokio::select! {
            msg = ws.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let t = t.as_str();
                    if t.contains("listenKeyExpired") {
                        return Ok(());
                    }
                    if t.contains("ACCOUNT_UPDATE") || t.contains("ORDER_TRADE_UPDATE") {
                        touch(subject);
                    }
                }
                Some(Ok(Message::Ping(p))) => {
                    let _ = ws.send(Message::Pong(p)).await;
                }
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(crate::error::Error::internal(format!("Aster stream: {e}"))),
            },
            _ = keep.tick() => {
                a.signed(Method::PUT, "/fapi/v3/listenKey", vec![]).await?;
            }
        }
    }
}

async fn stream(subject: String) {
    loop {
        if let Err(e) = stream_once(&subject).await {
            note_failure(&subject, &e.message);
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Keep one stream per copied trader: start new ones, end those nobody copies any more.
async fn streams_pass() {
    let want: HashSet<String> = match leaders().await {
        Ok(l) => l.into_iter().collect(),
        Err(e) => return eprintln!("[trading] leaders: {}", e.message),
    };
    let mut map = STREAMS.lock().unwrap();
    map.retain(|s, h| {
        let keep = want.contains(s) && !h.is_finished();
        if !keep {
            h.abort();
        }
        keep
    });
    for s in want {
        if !map.contains_key(&s) {
            let h = tokio::spawn(stream(s.clone())).abort_handle();
            map.insert(s, h);
        }
    }
}

/// How many traders are watched live (for the admin and tests).
pub fn live_streams() -> usize {
    STREAMS.lock().unwrap().len()
}

/// The loops: copied traders live (streams), and every 30 seconds in case a stream drops; anyone
/// who just traded through Orvyn at once; everyone else every minute. Once per process; off with
/// ORVYN_TRADING_LOOPS=off.
pub fn start_background() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if std::env::var("ORVYN_TRADING_LOOPS").is_ok_and(|v| v == "off") {
        return;
    }
    ONCE.call_once(|| {
        tokio::spawn(async {
            let mut sweep = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = WAKE.notified() => {}
                }
                let all = sweep.elapsed() >= Duration::from_secs(30);
                if all {
                    sweep = tokio::time::Instant::now();
                }
                fast_pass(all).await;
            }
        });
        tokio::spawn(async {
            let mut t = tokio::time::interval(Duration::from_secs(60));
            loop {
                t.tick().await;
                slow_pass().await;
            }
        });
        tokio::spawn(async {
            let mut t = tokio::time::interval(Duration::from_secs(30));
            loop {
                t.tick().await;
                streams_pass().await;
            }
        });
    });
}

/// For tests and the admin: one full pass over an account now.
pub async fn refresh(subject: &str) -> Result<Value> {
    let synced = run(subject).await?;
    let a = account(subject).await?;
    income(&a).await?;
    stats(subject).await?;
    Ok(json!({ "moves": synced.map(|s| s.moves.len()).unwrap_or(0) }))
}
