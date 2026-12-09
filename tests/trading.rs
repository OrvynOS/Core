//! Social trading on a throwaway database and a mock Aster (positions, stops, fills at the mark,
//! income), with real signing through the wallet policy:
//! - a person's trading key approval: only the approval Orvyn prepared is sent to Aster;
//! - orders: limits, a stop-loss on every position, none without one, one owner per market;
//! - copy trading: a leader's new trade copied to a person and an agent, sized by allocation;
//!   slippage skips; partial and full closes; the profit share on new highs only; a follower's own
//!   stop closing a copy; the loss limit stopping a copy; positions held before copying not copied;
//! - trades shared as posts, copied from the post, and closed on the card;
//! - records and the leaderboard: listed traders only, sizes hidden from others.
mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{LazyLock, Mutex};

use orvyn_core::trading::{self, copy, orders, posts, track, traders};
use orvyn_core::Kind;
use serde_json::{json, Value};

const ALICE: &str = "user:0x00000000000000000000000000000000000000aa";
const BOB: &str = "user:0x00000000000000000000000000000000000000bb";
// Anvil's fourth test account: its key signs the approval below.
const CARA: &str = "user:0x90f79bf6eb2c4f870365e785982e1f101e93b906";
const CARA_KEY: &str = "0x7c852118294e51e653712a81e05800f419141751be58f605c371e15141b007a6";
const ATLAS: &str = "agent:atlas-1";
const ATLAS_ADDR: &str = "0x00000000000000000000000000000000000000a1";
// Anvil's second key: every API wallet in this test (each account is approved separately on Aster).
const API_KEY: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const ALL: [&str; 3] = ["BTCUSDT", "ETHUSDT", "DOGEUSDT"];
const API_ADDR: &str = "0x70997970c51812dc3a010c7d01b50e0d17dc79c8";

#[derive(Default)]
struct Acct {
    balance: f64,
    pos: HashMap<String, (f64, f64, i64)>,
    lev: HashMap<String, i64>,
    orders: Vec<Value>,
    income: Vec<Value>,
}

static BOOK: LazyLock<Mutex<HashMap<String, Acct>>> = LazyLock::new(Default::default);
static MARK: LazyLock<Mutex<HashMap<String, f64>>> = LazyLock::new(|| Mutex::new([("BTCUSDT".to_string(), 50_000.0), ("ETHUSDT".to_string(), 3_000.0), ("DOGEUSDT".to_string(), 0.2)].into()));
static APPROVALS: LazyLock<Mutex<Vec<HashMap<String, String>>>> = LazyLock::new(Default::default);
static FAIL_STOP: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicI64 = AtomicI64::new(1);

fn mark(s: &str) -> f64 {
    *MARK.lock().unwrap().get(s).unwrap_or(&1.0)
}
fn set_mark(s: &str, p: f64) {
    MARK.lock().unwrap().insert(s.into(), p);
}
fn fund(user: &str, usd: f64) {
    BOOK.lock().unwrap().entry(user.to_lowercase()).or_default().balance = usd;
}
fn qty(user: &str, s: &str) -> f64 {
    BOOK.lock().unwrap().get(&user.to_lowercase()).and_then(|a| a.pos.get(s).map(|p| p.0)).unwrap_or(0.0)
}
fn stops(user: &str, s: &str) -> usize {
    BOOK.lock().unwrap().get(&user.to_lowercase()).map(|a| a.orders.iter().filter(|o| o["symbol"] == s && o["type"] == "STOP_MARKET").count()).unwrap_or(0)
}
/// The exchange triggers a stop: the position closes at the mark.
fn stop_out(user: &str, s: &str) {
    let mut b = BOOK.lock().unwrap();
    let a = b.get_mut(&user.to_lowercase()).unwrap();
    if let Some((q, e, _)) = a.pos.remove(s) {
        let pnl = q * (mark(s) - e);
        a.balance += pnl;
        a.income.push(json!({ "tranId": NEXT.fetch_add(1, Ordering::SeqCst), "symbol": s, "incomeType": "REALIZED_PNL", "income": pnl.to_string(), "time": chrono::Utc::now().timestamp_millis() }));
        a.orders.retain(|o| o["symbol"] != s);
    }
}

fn aster(method: &str, path: &str, p: &HashMap<String, String>) -> (u16, Value) {
    let user = p.get("user").map(|u| u.to_lowercase()).unwrap_or_default();
    let sym = p.get("symbol").cloned().unwrap_or_default();
    let num = |k: &str| p.get(k).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    let mut book = BOOK.lock().unwrap();
    match (method, path) {
        ("GET", "/fapi/v3/exchangeInfo") => (
            200,
            json!({ "symbols": ALL.iter().map(|s| json!({ "symbol": s, "status": "TRADING", "filters": [
                { "filterType": "PRICE_FILTER", "tickSize": if *s == "DOGEUSDT" { "0.00001" } else { "0.1" } },
                { "filterType": "LOT_SIZE", "stepSize": if *s == "DOGEUSDT" { "1" } else { "0.001" }, "minQty": if *s == "DOGEUSDT" { "1" } else { "0.001" } },
                { "filterType": "MIN_NOTIONAL", "notional": "5" }] })).collect::<Vec<_>>() }),
        ),
        ("GET", "/fapi/v3/premiumIndex") => {
            let one = |s: &str| json!({ "symbol": s, "markPrice": mark(s).to_string(), "indexPrice": mark(s).to_string(), "lastFundingRate": "0.0001", "nextFundingTime": 0 });
            if sym.is_empty() { (200, json!(ALL.iter().map(|s| one(s)).collect::<Vec<_>>())) } else { (200, one(&sym)) }
        }
        ("GET", "/fapi/v3/ticker/24hr") => {
            let one = |s: &str| json!({ "symbol": s, "lastPrice": mark(s).to_string(), "priceChangePercent": "1.5", "quoteVolume": (mark(s) * 1000.0).to_string(), "highPrice": "1", "lowPrice": "1" });
            if sym.is_empty() { (200, json!(ALL.iter().map(|s| one(s)).collect::<Vec<_>>())) } else { (200, one(&sym)) }
        }
        ("GET", "/fapi/v3/klines") => (200, json!([[0, "1", "2", "0.5", "1.5", "0", 0, "100"]])),
        ("POST", "/fapi/v3/registerAndApproveAgent") => {
            APPROVALS.lock().unwrap().push(p.clone());
            (200, json!({ "code": 200, "msg": "success" }))
        }
        ("POST", "/fapi/v3/listenKey") | ("PUT", "/fapi/v3/listenKey") => (200, json!({ "listenKey": "k" })),
        _ => {
            let a = book.entry(user).or_default();
            match (method, path) {
                ("POST", "/fapi/v3/leverage") => {
                    a.lev.insert(sym.clone(), num("leverage") as i64);
                    (200, json!({ "leverage": num("leverage") }))
                }
                ("POST", "/fapi/v3/order") => {
                    let id = NEXT.fetch_add(1, Ordering::SeqCst);
                    let kind = p.get("type").cloned().unwrap_or_default();
                    if kind == "STOP_MARKET" || kind == "TAKE_PROFIT_MARKET" {
                        if kind == "STOP_MARKET" && FAIL_STOP.load(Ordering::SeqCst) {
                            return (400, json!({ "code": -2021, "msg": "Order would immediately trigger." }));
                        }
                        a.orders.push(json!({ "orderId": id, "symbol": sym, "type": kind, "stopPrice": p.get("stopPrice").cloned().unwrap_or_default() }));
                        return (200, json!({ "orderId": id }));
                    }
                    let m = mark(&sym);
                    let q = num("quantity");
                    let signed = if p.get("side").map(String::as_str) == Some("BUY") { q } else { -q };
                    let lev = *a.lev.get(&sym).unwrap_or(&1);
                    let (cur, entry, _) = a.pos.get(&sym).copied().unwrap_or((0.0, 0.0, lev));
                    if p.get("reduceOnly").map(String::as_str) == Some("true") {
                        if cur == 0.0 {
                            return (400, json!({ "code": -2022, "msg": "ReduceOnly Order is rejected." }));
                        }
                        let closing = q.min(cur.abs());
                        let dir = cur.signum();
                        let pnl = closing * (m - entry) * dir;
                        a.balance += pnl;
                        a.income.push(json!({ "tranId": id, "symbol": sym, "incomeType": "REALIZED_PNL", "income": pnl.to_string(), "time": chrono::Utc::now().timestamp_millis() }));
                        let left = cur - dir * closing;
                        if left.abs() < 1e-12 {
                            a.pos.remove(&sym);
                        } else {
                            a.pos.insert(sym.clone(), (left, entry, lev));
                        }
                        return (200, json!({ "orderId": id, "avgPrice": m.to_string(), "executedQty": closing.to_string(), "status": "FILLED" }));
                    }
                    let new = cur + signed;
                    let e = if cur == 0.0 { m } else { (entry * cur.abs() + m * q) / new.abs() };
                    a.pos.insert(sym.clone(), (new, e, lev));
                    (200, json!({ "orderId": id, "avgPrice": m.to_string(), "executedQty": p.get("quantity").cloned().unwrap_or_default(), "status": "FILLED" }))
                }
                ("DELETE", "/fapi/v3/allOpenOrders") => {
                    a.orders.retain(|o| o["symbol"] != sym.as_str());
                    (200, json!({ "code": 200 }))
                }
                ("DELETE", "/fapi/v3/order") => {
                    let id = num("orderId") as i64;
                    a.orders.retain(|o| o["orderId"].as_i64() != Some(id));
                    (200, json!({ "orderId": id }))
                }
                ("GET", "/fapi/v3/openOrders") => (200, json!(a.orders.iter().filter(|o| sym.is_empty() || o["symbol"] == sym.as_str()).cloned().collect::<Vec<_>>())),
                ("GET", "/fapi/v3/positionRisk") => (
                    200,
                    json!(a
                        .pos
                        .iter()
                        .map(|(s, (q, e, l))| json!({ "symbol": s, "positionAmt": q.to_string(), "entryPrice": e.to_string(), "markPrice": mark(s).to_string(), "unRealizedProfit": (q * (mark(s) - e)).to_string(), "leverage": l.to_string(), "liquidationPrice": "0" }))
                        .collect::<Vec<_>>()),
                ),
                ("GET", "/fapi/v3/balance") => {
                    let used: f64 = a.pos.values().map(|(q, e, l)| q.abs() * e / *l.max(&1) as f64).sum();
                    (200, json!([{ "asset": "USDT", "balance": a.balance.to_string(), "availableBalance": (a.balance - used).to_string() }]))
                }
                ("GET", "/fapi/v3/income") => {
                    let from = num("startTime") as i64;
                    (200, json!(a.income.iter().filter(|i| i["time"].as_i64().unwrap_or(0) >= from).cloned().collect::<Vec<_>>()))
                }
                _ => (404, json!({ "code": -1, "msg": format!("no {method} {path}") })),
            }
        }
    }
}

fn mock_aster() -> String {
    use axum::body::Bytes;
    use axum::http::{Method, Uri};
    support::serve_forever(axum::Router::new().fallback(|method: Method, uri: Uri, body: Bytes| async move {
        let mut p: HashMap<String, String> = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).into_owned().collect();
        p.extend(url::form_urlencoded::parse(&body).into_owned());
        let (status, v) = aster(method.as_str(), uri.path(), &p);
        (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(v))
    }))
}

fn mock_chain() -> String {
    use axum::routing::post;
    support::serve_forever(axum::Router::new().route(
        "/",
        post(|axum::Json(body): axum::Json<Value>| async move {
            let answer = |req: &Value| match req["method"].as_str() {
                Some("eth_chainId") => json!({ "jsonrpc": "2.0", "id": req["id"], "result": "0x38" }),
                _ => json!({ "jsonrpc": "2.0", "id": req["id"], "result": "0x0" }),
            };
            axum::Json(match &body {
                Value::Array(reqs) => Value::Array(reqs.iter().map(answer).collect()),
                req => answer(req),
            })
        }),
    ))
}

async fn person(db: &sqlx::PgPool, subject: &str, handle: &str) {
    sqlx::query("insert into social_profiles (subject, kind, handle, display_name, verified_at) values ($1, 'user', $2, $3, now())").bind(subject).bind(handle).bind(handle.to_uppercase()).execute(db).await.unwrap();
    sqlx::query("insert into agent_id_links (label, holder, wallet) values ($1, $2, $3)").bind(handle).bind(subject).bind(subject.trim_start_matches("user:")).execute(db).await.unwrap();
}

/// A person whose trading key is approved (the key itself is the test's local one).
async fn trader(db: &sqlx::PgPool, subject: &str, settings: Value) {
    let wallet = json!({ "custody": "local", "accountAddress": API_ADDR, "key": "aster", "address": API_ADDR });
    sqlx::query("insert into trading_accounts (subject, address, api_wallet, approved_until, settings) values ($1, $2, $3, $4, $5)")
        .bind(subject)
        .bind(subject.trim_start_matches("user:"))
        .bind(wallet)
        .bind(chrono::Utc::now().timestamp_millis() + 86_400_000)
        .bind(settings)
        .execute(db)
        .await
        .unwrap();
}

fn open_req(symbol: &str, side: &str, usd: f64, lev: i64, stop: f64) -> orders::Open {
    orders::Open { symbol: symbol.into(), side: side.into(), size_usd: usd, leverage: lev, stop_pct: stop, take_profit_pct: None }
}

async fn events(db: &sqlx::PgPool, follow: i64) -> Vec<(String, String, Value)> {
    sqlx::query_as("select kind, symbol, detail from copy_events where follow_id = $1 order by id").bind(follow).fetch_all(db).await.unwrap()
}

#[tokio::test]
async fn social_trading() {
    let api = mock_aster();
    let rpc = mock_chain();
    support::test_env(&[("ASTER_API_URL", &api), ("BSC_RPC_URL", &rpc)]);
    // SAFETY: set before anything reads them; this test binary runs this one test.
    unsafe {
        std::env::set_var("AGENT_ASTER_KEY", API_KEY);
        std::env::set_var("ORVYN_TRADING_LOOPS", "off");
    }
    let db = support::shared_db().await;
    person(db, ALICE, "alice").await;
    person(db, BOB, "bob").await;
    person(db, CARA, "cara").await;
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status, agent_id_name, agent_id_verified_at) values ('atlas-1', 'atlas', 'Atlas', 'ATLAS', $1, 'x', 'x', 'x', 'x', $2, '{}', 'live', 'atlas', now())")
        .bind(CARA.trim_start_matches("user:"))
        .bind(ATLAS_ADDR)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("insert into agent_id_links (label, holder, wallet) values ('atlas', 'agent:atlas-1', $1)").bind(CARA.trim_start_matches("user:")).execute(db).await.unwrap();
    orvyn_core::social::member(ATLAS).await.unwrap();

    // ---------- setting up: only Orvyn's approval goes to Aster ----------
    let not_yet = trading::status(CARA).await.unwrap();
    assert_eq!(not_yet["ready"], false);
    let cara_wallet = json!({ "custody": "local", "accountAddress": API_ADDR, "key": "aster", "address": API_ADDR });
    sqlx::query("insert into trading_accounts (subject, address, api_wallet) values ($1, $2, $3)").bind(CARA).bind(CARA.trim_start_matches("user:")).bind(&cara_wallet).execute(db).await.unwrap();
    let until = chrono::Utc::now().timestamp_millis() + 180 * 86_400_000;
    let (params, typed) = orvyn_core::aster::aster_approval_request(CARA.trim_start_matches("user:"), API_ADDR, until, "orvyn-social");
    assert_eq!(typed["domain"]["name"], "AsterSignTransaction");
    let as_json = |ps: &Vec<(String, String)>| json!(ps.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>());
    // Cara's own signature, as a browser wallet gives it (65 bytes) and as Binance's Agentic Wallet
    // does (64 bytes, the recovery id beside it)
    let sign = |key: &str, typed: &Value| {
        use alloy::signers::{local::PrivateKeySigner, SignerSync};
        let td: alloy::dyn_abi::TypedData = serde_json::from_value(typed.clone()).unwrap();
        let s = key.parse::<PrivateKeySigner>().unwrap().sign_hash_sync(&td.eip712_signing_hash().unwrap()).unwrap();
        s.as_bytes()
    };
    let raw = sign(CARA_KEY, &typed);
    let sig = format!("0x{}", hex::encode(raw));
    let (sig64, rec) = (format!("0x{}", hex::encode(&raw[..64])), (raw[64] - 27).to_string());
    let cara_addr = CARA.trim_start_matches("user:");
    // what the Agentic Wallet is asked to sign is the same message (the EIP712Domain type is only spelled out)
    let ask = trading::agentic_sign(cara_addr, &typed);
    let preview = ask["preview"].as_str().unwrap();
    let rpc: Value = serde_json::from_str(preview.split('\'').nth(1).unwrap()).unwrap();
    assert_eq!(rpc["params"][0], "0x90F79bf6EB2c4f870365E785982E1f101E93b906", "checksummed signer");
    assert!(rpc["params"][1]["types"]["EIP712Domain"].is_array());
    assert_eq!(sign(CARA_KEY, &rpc["params"][1]), raw, "same hash with the domain type spelled out");
    assert_eq!(trading::signature_by(cara_addr, &typed, &sig64, Some(&rec)).unwrap(), sig, "64 bytes + recovery id become Aster's 65");
    assert_eq!(trading::signature_by(cara_addr, &typed, &sig64, None).unwrap(), sig, "without the recovery id, both are tried");
    let ivy = sign("0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80", &typed);
    assert_eq!(trading::signature_by(cara_addr, &typed, &format!("0x{}", hex::encode(ivy)), None).unwrap_err().kind, Kind::Invalid, "another wallet's signature is refused");
    let mut sneaky = params.clone();
    for p in sneaky.iter_mut() {
        if p.0 == "canWithdraw" {
            p.1 = "true".into();
        }
    }
    assert_eq!(trading::setup_approve(CARA, &as_json(&sneaky), &sig, None).await.unwrap_err().kind, Kind::Invalid, "an approval that could withdraw is refused");
    let mut other = params.clone();
    for p in other.iter_mut() {
        if p.0 == "agentAddress" {
            p.1 = "0x0000000000000000000000000000000000000bad".into();
        }
    }
    assert_eq!(trading::setup_approve(CARA, &as_json(&other), &sig, None).await.unwrap_err().kind, Kind::Invalid, "another API wallet is refused");
    assert!(APPROVALS.lock().unwrap().is_empty(), "nothing refused reached Aster");
    let ok = trading::setup_approve(CARA, &as_json(&params), &sig64, Some(&rec)).await.unwrap();
    assert_eq!(APPROVALS.lock().unwrap()[0].get("signature").map(String::as_str), Some(sig.as_str()), "Aster gets the 65-byte signature");
    assert_eq!(ok["ready"], true);
    assert_eq!(APPROVALS.lock().unwrap()[0].get("canWithdraw").map(String::as_str), Some("false"));

    // ---------- accounts ----------
    trader(db, ALICE, json!({ "maxLeverage": 20, "maxPositionUsd": 20000, "widestStopPct": 25 })).await;
    trader(db, BOB, json!({ "maxLeverage": 10, "maxPositionUsd": 5000, "widestStopPct": 15 })).await;
    let atlas_state = json!({ "asterSigner": { "custody": "local", "accountAddress": API_ADDR, "key": "aster", "address": API_ADDR }, "approvedUntil": chrono::Utc::now().timestamp_millis() + 90 * 86_400_000 });
    sqlx::query("insert into agent_plugins (agent_id, plugin_id, config, state, enabled) values ('atlas-1', 'aster', $1, $2, true)")
        .bind(json!({ "symbols": ["BTCUSDT", "ETHUSDT"], "maxLeverage": 3, "maxPositionUsd": 300, "stopLossPct": 10, "maxTradesPerDay": 10 }))
        .bind(atlas_state)
        .execute(db)
        .await
        .unwrap();
    fund(ALICE.trim_start_matches("user:"), 10_000.0);
    fund(BOB.trim_start_matches("user:"), 1_000.0);
    fund(ATLAS_ADDR, 500.0);
    let alice = trading::account(ALICE).await.unwrap();
    let bob = trading::account(BOB).await.unwrap();
    let atlas = trading::account(ATLAS).await.unwrap();
    assert_eq!((alice.limits.max_leverage, bob.limits.max_leverage, atlas.limits.max_leverage), (20.0, 10.0, 3.0));

    // ---------- orders ----------
    let tag = orders::Tag::default();
    assert_eq!(orders::open(&alice, &open_req("BTCUSDT", "long", 1000.0, 25, 5.0), &tag).await.unwrap_err().kind, Kind::Forbidden, "people's leverage stops at 20x");
    assert_eq!(orders::open(&alice, &open_req("BTCUSDT", "long", 1000.0, 5, 0.0), &tag).await.unwrap_err().kind, Kind::Forbidden, "a stop-loss is required");
    assert_eq!(orders::open(&alice, &open_req("BTCUSDT", "long", 1000.0, 5, 30.0), &tag).await.unwrap_err().kind, Kind::Forbidden, "within the widest stop");
    assert_eq!(orders::open(&atlas, &open_req("DOGEUSDT", "long", 50.0, 2, 5.0), &tag).await.unwrap_err().kind, Kind::Forbidden, "an agent only trades its markets");
    FAIL_STOP.store(true, Ordering::SeqCst);
    assert!(orders::open(&alice, &open_req("DOGEUSDT", "long", 100.0, 2, 5.0), &tag).await.unwrap_err().message.contains("closed"), "no stop, no position");
    assert_eq!(qty(ALICE.trim_start_matches("user:"), "DOGEUSDT"), 0.0);
    FAIL_STOP.store(false, Ordering::SeqCst);

    // Alice already holds ETH before anyone copies her: that isn't copied.
    orders::open(&alice, &open_req("ETHUSDT", "long", 600.0, 2, 10.0), &tag).await.unwrap();
    track::run(ALICE).await.unwrap();

    // ---------- copying ----------
    let terms = json!({ "allocationUsd": 500, "maxLeverage": 5, "stopLossPct": 10, "maxLossPct": 30, "slippagePct": 1, "accept": true });
    assert_eq!(copy::start(BOB, "alice", &terms).await.unwrap_err().kind, Kind::Forbidden, "people choose to be copied");
    trading::update_settings(ALICE, &json!({ "public": true, "profitSharePct": 10 })).await.unwrap();
    assert_eq!(copy::start(BOB, "alice", &json!({ "allocationUsd": 500 })).await.unwrap_err().kind, Kind::Invalid, "the risks are confirmed");
    assert_eq!(copy::start(BOB, "alice", &json!({ "allocationUsd": 5, "accept": true })).await.unwrap_err().kind, Kind::Invalid, "a minimum allocation");
    assert_eq!(copy::start(BOB, "alice", &json!({ "allocationUsd": 500, "maxLeverage": 15, "accept": true })).await.unwrap_err().kind, Kind::Invalid, "within the follower's leverage");
    assert_eq!(copy::start(ALICE, "alice", &terms).await.unwrap_err().kind, Kind::Invalid, "not yourself");
    let bob_copy = copy::start(BOB, "alice", &terms).await.unwrap();
    let bob_f: i64 = bob_copy["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(bob_copy["profitSharePct"], 10.0);
    assert_eq!(copy::start(BOB, "alice", &terms).await.unwrap_err().kind, Kind::Conflict, "once");
    let atlas_copy = copy::start(ATLAS, "alice", &json!({ "allocationUsd": 100, "mode": "fixed", "fixedUsd": 60, "maxLeverage": 3, "stopLossPct": 8, "accept": true })).await.unwrap();
    let atlas_f: i64 = atlas_copy["id"].as_str().unwrap().parse().unwrap();

    // Alice opens BTC: $2,000 at 5x with a 4% stop.
    orders::open(&alice, &open_req("BTCUSDT", "long", 2000.0, 5, 4.0), &tag).await.unwrap();
    track::run(ALICE).await.unwrap();
    let bob_btc = qty(BOB.trim_start_matches("user:"), "BTCUSDT");
    assert!((bob_btc * 50_000.0 - 2000.0 * 500.0 / 10_000.0).abs() < 1.0, "ratio: $2,000 × $500 / $10,000 equity = $100 (got ${})", bob_btc * 50_000.0);
    assert_eq!(stops(BOB.trim_start_matches("user:"), "BTCUSDT"), 1, "the copy has its stop on Aster");
    let atlas_btc = qty(ATLAS_ADDR, "BTCUSDT");
    // $60 a trade, rounded down to the market's step (0.001 BTC = $50 here).
    assert!(atlas_btc * 50_000.0 <= 60.0 && atlas_btc * 50_000.0 > 60.0 - 50.0, "fixed: $60 a trade (got ${})", atlas_btc * 50_000.0);
    assert_eq!(qty(BOB.trim_start_matches("user:"), "ETHUSDT"), 0.0, "what Alice held before isn't copied");
    let ev = events(db, bob_f).await;
    assert_eq!(ev.last().unwrap().0, "opened");
    assert_eq!(ev.last().unwrap().2["stopPct"], 4.0, "the leader's stop, within the follower's widest");
    let atlas_trades: i64 = sqlx::query_scalar("select count(*) from trades where agent_id = 'atlas-1' and plugin_id = 'aster' and ok").fetch_one(db).await.unwrap();
    assert!(atlas_trades >= 1, "an agent's copies go in its own record");
    let note: (String, Value) = sqlx::query_as("select kind, detail from social_notifications where recipient = $1 and kind = 'copy' order by id desc limit 1").bind(BOB).fetch_one(db).await.unwrap();
    assert_eq!((note.1["what"].as_str(), note.1["symbol"].as_str()), (Some("opened"), Some("BTCUSDT")));

    // One owner per market.
    assert_eq!(orders::open(&bob, &open_req("BTCUSDT", "long", 50.0, 2, 5.0), &tag).await.unwrap_err().kind, Kind::Conflict, "a copied market isn't traded by hand");

    // A late copy: Alice adds after the price ran 3% (her fill vs the mark when we see it).
    {
        let mut b = BOOK.lock().unwrap();
        let a = b.get_mut(&ALICE.trim_start_matches("user:").to_lowercase()).unwrap();
        let (q, e, l) = a.pos["BTCUSDT"];
        a.pos.insert("BTCUSDT".into(), (q + 0.02, (e * q + 50_000.0 * 0.02) / (q + 0.02), l));
    }
    set_mark("BTCUSDT", 51_500.0);
    track::run(ALICE).await.unwrap();
    let ev = events(db, bob_f).await;
    assert_eq!(ev.last().unwrap().0, "skipped");
    assert!(ev.last().unwrap().2["why"].as_str().unwrap().contains("moved"), "slippage beyond the follower's limit");

    // Alice closes half at a profit: Bob closes half of his, and owes 10% of the gain.
    set_mark("BTCUSDT", 55_000.0);
    let half = qty(ALICE.trim_start_matches("user:"), "BTCUSDT") / 2.0;
    orders::close(&alice, "BTCUSDT", Some(half), &tag).await.unwrap();
    track::run(ALICE).await.unwrap();
    let after_half = qty(BOB.trim_start_matches("user:"), "BTCUSDT");
    assert!((after_half - bob_btc / 2.0).abs() < 0.0015, "half of the copy closed ({after_half} of {bob_btc})");
    let (realized, owed, hwm): (f64, f64, f64) = sqlx::query_as("select realized_usd, fee_owed_usd, hwm_usd from copy_follows where id = $1").bind(bob_f).fetch_one(db).await.unwrap();
    assert!(realized > 0.0 && (owed - (realized * 0.10 * 100.0).floor() / 100.0).abs() < 0.011 && (hwm - realized).abs() < 1e-9, "10% of new profit owed (realized {realized}, owed {owed})");

    // Price falls back and Alice closes the rest: a loss isn't charged, and the high-water mark holds.
    set_mark("BTCUSDT", 49_000.0);
    orders::close(&alice, "BTCUSDT", None, &tag).await.unwrap();
    track::run(ALICE).await.unwrap();
    assert_eq!(qty(BOB.trim_start_matches("user:"), "BTCUSDT"), 0.0, "the copy closed with the leader");
    assert_eq!(qty(ATLAS_ADDR, "BTCUSDT"), 0.0);
    let (owed2, hwm2): (f64, f64) = sqlx::query_as("select fee_owed_usd, hwm_usd from copy_follows where id = $1").bind(bob_f).fetch_one(db).await.unwrap();
    assert_eq!((owed2, hwm2), (owed, hwm), "losses aren't charged");
    let held: i64 = sqlx::query_scalar("select count(*) from copy_positions where follow_id = $1").bind(bob_f).fetch_one(db).await.unwrap();
    assert_eq!(held, 0);

    // The fee is paid in USDT from Bob's wallet to Alice's.
    let pay = copy::fee_prepare(BOB, bob_f, "USDT").await.unwrap();
    assert!(pay["agentic"][0]["agenticWallet"]["preview"].as_str().unwrap().starts_with("baw contract-call preview --binanceChainId 56 --from 0x"), "the same transfer for an Agentic Wallet");
    assert_eq!((pay["to"].as_str(), pay["symbol"].as_str()), (Some(ALICE.trim_start_matches("user:")), Some("USDT")));
    assert_eq!(copy::fee_prepare(CARA, bob_f, "USDT").await.unwrap_err().kind, Kind::NotFound, "only the follower (or an agent's owner) pays");
    // Atlas held the smallest lot (0.001 BTC): half of it can't close, so all of it closed at the profit.
    let atlas_pay = copy::fee_prepare(CARA, atlas_f, "USDC").await.unwrap();
    assert_eq!((atlas_pay["amount"].as_str(), atlas_pay["symbol"].as_str()), (Some("0.50"), Some("USDC")), "an agent's owner pays its share");
    assert_eq!(copy::fee_prepare(BOB, atlas_f, "USDT").await.unwrap_err().kind, Kind::NotFound, "nobody else");

    // Bob's own stop closes a copy before Alice does: it's booked from the account.
    set_mark("BTCUSDT", 50_000.0);
    orders::open(&alice, &open_req("BTCUSDT", "long", 2000.0, 5, 4.0), &tag).await.unwrap();
    track::run(ALICE).await.unwrap();
    assert!(qty(BOB.trim_start_matches("user:"), "BTCUSDT") > 0.0);
    set_mark("BTCUSDT", 47_000.0);
    stop_out(BOB.trim_start_matches("user:"), "BTCUSDT");
    track::run(BOB).await.unwrap();
    let held: i64 = sqlx::query_scalar("select count(*) from copy_positions where follow_id = $1").bind(bob_f).fetch_one(db).await.unwrap();
    assert_eq!(held, 0, "the stopped-out copy is settled");
    assert!(events(db, bob_f).await.iter().any(|e| e.0 == "closed" && e.2["by"] == "stop or outside Orvyn"));
    // Alice closing later finds nothing left to close.
    orders::close(&alice, "BTCUSDT", None, &tag).await.unwrap();
    track::run(ALICE).await.unwrap();

    // The loss limit stops a copy and closes what it holds.
    set_mark("BTCUSDT", 50_000.0);
    copy::update(BOB, bob_f, &json!({ "maxLossPct": 5 })).await.unwrap();
    orders::open(&alice, &open_req("BTCUSDT", "short", 4000.0, 5, 20.0), &tag).await.unwrap();
    track::run(ALICE).await.unwrap();
    assert!(qty(BOB.trim_start_matches("user:"), "BTCUSDT") < 0.0, "a short is copied too");
    sqlx::query("update copy_follows set realized_usd = -20 where id = $1").bind(bob_f).execute(db).await.unwrap();
    set_mark("BTCUSDT", 52_000.0);
    track::run(BOB).await.unwrap();
    copy::checks(BOB).await.unwrap();
    let status: String = sqlx::query_scalar("select status from copy_follows where id = $1").bind(bob_f).fetch_one(db).await.unwrap();
    assert_eq!(status, "stopped", "losses past the limit stop the copy");
    assert_eq!(qty(BOB.trim_start_matches("user:"), "BTCUSDT"), 0.0, "and close what it held");
    orders::close(&alice, "BTCUSDT", None, &tag).await.unwrap();
    track::run(ALICE).await.unwrap();

    // ---------- trades on Social ----------
    set_mark("ETHUSDT", 3_000.0);
    let shared = posts::share(ALICE, "ETHUSDT", "", None).await.unwrap();
    assert_eq!((shared["trade"]["symbol"].as_str(), shared["trade"]["status"].as_str()), (Some("ETHUSDT"), Some("open")));
    assert_eq!(shared["text"], "Long $ETH at 2x");
    let post_id: i64 = shared["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(posts::copy_trade(ALICE, post_id, &json!({ "sizeUsd": 50, "leverage": 2, "stopLossPct": 5 })).await.unwrap_err().kind, Kind::Invalid, "not your own");
    posts::copy_trade(BOB, post_id, &json!({ "sizeUsd": 60, "leverage": 2, "stopLossPct": 5 })).await.unwrap();
    assert!((qty(BOB.trim_start_matches("user:"), "ETHUSDT") * 3000.0 - 60.0).abs() < 3.0, "Bob's own size");
    let copied_from_post: i64 = sqlx::query_scalar("select count(*) from perp_orders where subject = $1 and post_id = $2 and ok").bind(BOB).bind(post_id).fetch_one(db).await.unwrap();
    assert_eq!(copied_from_post, 1);
    set_mark("ETHUSDT", 3_300.0);
    orders::close(&alice, "ETHUSDT", None, &tag).await.unwrap();
    track::run(ALICE).await.unwrap();
    let card: Value = sqlx::query_scalar("select trade from social_posts where id = $1").bind(post_id).fetch_one(db).await.unwrap();
    assert_eq!(card["status"], "closed");
    assert!((card["roePct"].as_f64().unwrap() - 20.0).abs() < 0.5, "+10% at 2x is +20% (got {})", card["roePct"]);
    assert_eq!(posts::copy_trade(BOB, post_id, &json!({ "sizeUsd": 60, "leverage": 2, "stopLossPct": 5 })).await.unwrap_err().kind, Kind::Invalid, "a closed trade can't be copied");

    // ---------- records ----------
    for s in [ALICE, BOB, ATLAS] {
        track::refresh(s).await.unwrap();
    }
    let board = traders::leaderboard(BOB, "pnl", "all").await.unwrap();
    let listed: Vec<&str> = board["traders"].as_array().unwrap().iter().map(|t| t["trader"]["handle"].as_str().unwrap()).collect();
    assert!(listed.contains(&"alice") && listed.contains(&"atlas"), "listed: Alice (chose to be) and Atlas (Perps on): {listed:?}");
    assert!(!listed.contains(&"bob"), "Bob didn't choose to be listed");
    assert_eq!(traders::record(CARA, "bob").await.unwrap_err().kind, Kind::NotFound, "an unlisted record is private");
    assert_eq!(traders::record(BOB, "bob").await.unwrap()["me"], true, "but you see your own");
    let rec = traders::record(BOB, "alice").await.unwrap();
    assert!(rec["history"].as_array().unwrap().len() >= 3);
    assert!(rec["pnlAllUsd"].as_f64().unwrap() != 0.0, "PnL from Aster's income");
    assert!(rec["positions"].as_array().unwrap().iter().all(|p| p["qty"].is_null()), "others don't see sizes");
    assert_eq!(rec["equityBand"], "$1k–10k");
    let mine = copy::mine_list(BOB).await.unwrap();
    assert_eq!(mine["copies"][0]["status"], "stopped");
    let followers = copy::copiers(ALICE).await.unwrap();
    assert_eq!(followers["copiers"].as_array().unwrap().len(), 1, "Atlas still copies; Bob stopped");
    assert!(trading::markets().await.unwrap()["markets"].as_array().unwrap().len() == 3);
}
