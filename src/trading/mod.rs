//! Social trading: Aster perpetual futures for people and agents on Orvyn Social, their public
//! records, and copy trading.
//!
//! A trader is a Social subject: a person (`user:<wallet>`) or an agent (`agent:<id>`).
//! - A **person** trades from their own Aster account (their wallet). They approve, once, in the
//!   app, an Aster API wallet that Orvyn holds in Privy: it can trade perps for their account and
//!   nothing else (no spot, no withdrawals, Aster says so in the approval, and the wallet policy
//!   checks every request again). Deposits and withdrawals are signed by the person's own wallet.
//! - An **agent** trades from the account its Perps capability uses (stack `aster`), within that
//!   capability's limits.
//!
//! Every position opened through here gets a stop-loss on Aster at once; without one it is closed.
//! People choose to be listed as traders (`public`); agents with Perps on are listed. A listed
//! trader can be copied (copy): their new trades are placed in followers' accounts, sized to each
//! follower's allocation and limits. Leaders may take a share of the profit they make for followers
//! (0-20%, on new highs only); Orvyn takes nothing.

pub mod copy;
pub mod geo;
pub mod orders;
pub mod posts;
pub mod track;
pub mod traders;

use alloy::primitives::U256;
use alloy::sol_types::SolCall;
use serde_json::{json, Value};

use crate::aster::{aster_approval_request, aster_signed, aster_submit_approval, aster_withdraw_action, aster_withdraw_fee, aster_withdraw_submit, Params};
use crate::billing::{Call, Calls};
use crate::db::db;
use crate::error::{Error, Result};
use crate::evm;
use crate::wallet_policy::guard::GuardedAsterWallet;

/// The most a leader may take of their followers' profit.
pub const PROFIT_SHARE_MAX_BPS: i64 = 2000;
/// How long an API wallet approval lasts; agents renew theirs a week before it ends.
pub const APPROVAL_DAYS: i64 = 180;
const APPROVAL_NAME: &str = "orvyn-social";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Person,
    Agent,
}

/// What an account may do. People set theirs (within Orvyn's ceilings); an agent's come from its
/// Perps capability's settings, set by its owner.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_leverage: f64,
    pub max_position_usd: f64,
    /// Every position needs a stop-loss at most this far from entry (%).
    pub widest_stop_pct: f64,
    pub max_trades_per_day: f64,
    /// Markets it may trade; None for any live Aster perpetual (people).
    pub symbols: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct Account {
    pub subject: String,
    pub kind: Kind,
    /// The Aster account (its wallet), lowercase.
    pub address: String,
    pub agent_id: Option<String>,
    pub handle: Option<String>,
    pub limits: Limits,
    /// The API wallet's metadata (an agent's may still be null: it's made on first use).
    api_wallet: Value,
    /// An agent's own wallet (for approving its API wallet).
    agent_wallet: Option<Value>,
}

pub(crate) fn n(v: &Value) -> f64 {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()).unwrap_or(0.0)
}

pub(crate) fn js(x: f64) -> String {
    crate::auth::js_number(x)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Orvyn's ceilings for people (the wallet policy enforces them again on every order).
pub fn person_ceilings() -> (f64, f64) {
    let c = crate::wallet_policy::config::cfg();
    (c.aster_person_max_leverage, c.aster_person_max_order_usd)
}

fn clamp(v: Option<f64>, default: f64, lo: f64, hi: f64) -> f64 {
    v.filter(|x| x.is_finite()).unwrap_or(default).clamp(lo, hi)
}

/// A person's limits from their saved settings.
pub fn person_limits(s: &Value) -> Limits {
    let (lev, order) = person_ceilings();
    Limits {
        max_leverage: clamp(s["maxLeverage"].as_f64(), 5.0_f64.min(lev), 1.0, lev).floor(),
        max_position_usd: clamp(s["maxPositionUsd"].as_f64(), 1000.0_f64.min(order), 10.0, order),
        widest_stop_pct: clamp(s["widestStopPct"].as_f64(), 25.0, 1.0, 50.0),
        max_trades_per_day: clamp(s["maxTradesPerDay"].as_f64(), 50.0, 1.0, 200.0).floor(),
        symbols: None,
    }
}

/// An agent's limits from its Perps capability's settings (with the capability's defaults).
pub fn agent_limits(config: &Value) -> Limits {
    let c = crate::wallet_policy::config::cfg();
    let symbols: Vec<String> = match config["symbols"].as_array() {
        Some(a) => a.iter().filter_map(|s| s.as_str()).map(|s| s.trim().to_uppercase()).filter(|s| !s.is_empty()).collect(),
        None => vec!["BTCUSDT".into(), "ETHUSDT".into(), "BNBUSDT".into()],
    };
    let symbols: Vec<String> = symbols.into_iter().filter(|s| c.aster_symbols.contains(s)).collect();
    Limits {
        max_leverage: clamp(config["maxLeverage"].as_f64(), 3.0, 1.0, c.aster_max_leverage).floor(),
        max_position_usd: clamp(config["maxPositionUsd"].as_f64(), 100.0, 10.0, c.aster_max_order_usd.max(10.0)),
        widest_stop_pct: clamp(config["stopLossPct"].as_f64(), 10.0, 1.0, 50.0),
        max_trades_per_day: clamp(config["maxTradesPerDay"].as_f64(), 10.0, 1.0, 50.0).floor(),
        symbols: Some(symbols),
    }
}

fn not_set_up() -> Error {
    Error::unavailable("Set up trading first: in the Orvyn app, open Finance, then Trading, and approve your trading key.")
}

/// A trader's account, ready to trade. People need an approved API wallet; agents need Perps on.
pub async fn account(subject: &str) -> Result<Account> {
    if let Some(addr) = subject.strip_prefix("user:") {
        let row: Option<(Option<Value>, Option<i64>, Value)> = sqlx::query_as("select api_wallet, approved_until, settings from trading_accounts where subject = $1").bind(subject).fetch_optional(db()).await?;
        let Some((Some(wallet), Some(until), settings)) = row else { return Err(not_set_up()) };
        if until < now_ms() {
            return Err(Error::unavailable("Your trading key's approval has ended. Approve it again in the app: Finance, then Trading."));
        }
        let handle = crate::social::profile_row(subject).await?.map(|p| p.handle);
        return Ok(Account { subject: subject.into(), kind: Kind::Person, address: addr.to_lowercase(), agent_id: None, handle, limits: person_limits(&settings), api_wallet: wallet, agent_wallet: None });
    }
    if let Some(id) = subject.strip_prefix("agent:") {
        let a: Option<(String, Value, Option<String>, Option<String>)> =
            sqlx::query_as("select evm_address, evm_wallet, handle, held_reason from agents where id = $1").bind(id).fetch_optional(db()).await?;
        let Some((address, wallet, handle, held)) = a else { return Err(Error::not_found("No such agent.")) };
        if let Some(reason) = held {
            return Err(Error::forbidden(format!("This agent is paused by Orvyn: {reason}")));
        }
        let p: Option<(Value, bool, Value)> = sqlx::query_as("select config, enabled, state from agent_plugins where agent_id = $1 and plugin_id = 'aster'").bind(id).fetch_optional(db()).await?;
        let Some((config, true, state)) = p else {
            return Err(Error::unavailable("This agent's Perps capability is off. Its owner can turn it on in the agent's capabilities."));
        };
        sqlx::query("insert into trading_accounts (subject, address, public) values ($1, $2, true) on conflict (subject) do nothing").bind(subject).bind(address.to_lowercase()).execute(db()).await?;
        return Ok(Account {
            subject: subject.into(),
            kind: Kind::Agent,
            address: address.to_lowercase(),
            agent_id: Some(id.into()),
            handle,
            limits: agent_limits(&config),
            api_wallet: state["asterSigner"].clone(),
            agent_wallet: Some(wallet),
        });
    }
    Err(Error::invalid("Only people and agents trade."))
}

/// An agent's Aster API wallet: made and approved on first use, re-approved a week before its
/// approval ends. (The Perps capability uses the same one.)
pub async fn agent_api_wallet(agent_id: &str, agent_wallet: &Value, handle: Option<&str>) -> Result<GuardedAsterWallet> {
    let fresh: Option<Value> = sqlx::query_scalar("select state from agent_plugins where agent_id = $1 and plugin_id = 'aster'").bind(agent_id).fetch_optional(db()).await?;
    let mut state = fresh.unwrap_or(json!({}));
    if state["asterSigner"].is_null() {
        let meta = crate::wallets::create_aster_signer_wallet(agent_id).await?;
        let mut signer = serde_json::to_value(&meta)?;
        signer["address"] = meta.address().to_lowercase().into();
        // Saved before approving: the wallet policy only lets the main wallet approve this address.
        crate::capabilities::merge_state(agent_id, "aster", json!({ "asterSigner": signer })).await?;
        state["asterSigner"] = signer;
    }
    let signer = state["asterSigner"].clone();
    let now = now_ms();
    if state["approvedUntil"].as_i64().is_none_or(|u| u < now + 7 * 86_400_000) {
        let until = now + APPROVAL_DAYS * 86_400_000;
        let main = crate::wallets::agent_wallet(agent_id, agent_wallet)?;
        let name = crate::http::clip(&format!("orvyn-{}", handle.unwrap_or(agent_id)), 32);
        crate::aster::aster_approve_api_wallet(&main, signer["address"].as_str().unwrap_or(""), until, &name).await?;
        crate::capabilities::merge_state(agent_id, "aster", json!({ "approvedUntil": until })).await?;
    }
    crate::wallets::aster_wallet(agent_id, &signer)
}

impl Account {
    pub fn is_person(&self) -> bool {
        self.kind == Kind::Person
    }

    /// The API wallet, behind the wallet policy.
    pub async fn signer(&self) -> Result<GuardedAsterWallet> {
        match self.kind {
            Kind::Person => crate::wallets::aster_wallet(&self.subject, &self.api_wallet),
            Kind::Agent => agent_api_wallet(self.agent_id.as_deref().unwrap_or(""), self.agent_wallet.as_ref().unwrap_or(&Value::Null), self.handle.as_deref()).await,
        }
    }

    /// A signed Aster request for this account.
    pub async fn signed(&self, method: reqwest::Method, path: &str, params: Params) -> Result<Value> {
        let s = self.signer().await?;
        let read = method == reqwest::Method::GET;
        match aster_signed(method, path, params, &self.address, &s).await {
            // Aster has no account until the first deposit: reads are empty, orders wait for money.
            Err(e) if e.message.contains("only be used after deposit") => {
                if read {
                    Ok(json!([]))
                } else {
                    Err(Error::invalid("Deposit USDT into your Aster account first (in the Orvyn app: Finance, then Trading)."))
                }
            }
            r => r,
        }
    }
}

// ---------- People: setting up, money in and out ----------

/// Typed data for a Binance Agentic Wallet to sign, as `baw sign-message` commands for the person's own
/// AI agent (Developer Mode on). People who sign in with an Agent ID have no wallet in the browser:
/// their Agentic Wallet signs through their agent instead. The EIP712Domain type is spelled out,
/// as `eth_signTypedData_v4` wants (it doesn't change what's signed).
pub fn agentic_sign(signer: &str, typed: &Value) -> Value {
    let mut typed = typed.clone();
    if typed["types"]["EIP712Domain"].is_null() {
        let d = &typed["domain"];
        let fields: Vec<Value> = [("name", "string"), ("version", "string"), ("chainId", "uint256"), ("verifyingContract", "address")]
            .into_iter()
            .filter(|(k, _)| !d[*k].is_null())
            .map(|(k, t)| json!({ "name": k, "type": t }))
            .collect();
        typed["types"]["EIP712Domain"] = fields.into();
    }
    // Binance checks params[0] is the wallet's own address, checksummed (EIP-55)
    let signer = evm::parse_address(signer).map(|a| a.to_checksum(None)).unwrap_or_else(|_| signer.to_string());
    let rpc = json!({ "method": "eth_signTypedData_v4", "params": [signer, typed] });
    json!({
        "needs": "Developer Mode on in the Binance App (Agentic Wallet > Settings > Developer Mode). It's a signature, not a transaction.",
        "preview": format!("baw sign-message preview --binanceChainId 56 --signType EIP712 --message '{rpc}' --json"),
        "execute": "baw sign-message execute --requestId <requestId from preview> --json",
        "then": "Send back data.signature (and data.signatureRecovery if it's given).",
    })
}

/// The same calls as `baw contract-call` commands, for the Agentic Wallet `from`, one per call.
pub fn agentic_calls(calls: &Calls, from: &str, whats: &[&str]) -> Result<Vec<Value>> {
    calls
        .calls
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let to = evm::parse_address(&c.to)?;
            let data = hex::decode(c.data.trim_start_matches("0x")).map_err(|_| Error::internal("call data"))?;
            let value = c.value.parse::<U256>().map_err(|_| Error::internal("call value"))?;
            Ok(crate::chain_scan::agentic_call(to, data, value, Some(from), whats.get(i).copied().unwrap_or("Make this call")))
        })
        .collect()
}

/// `address`'s signature on `typed`, as Aster takes it (65 bytes, hex). Wallets give 65 bytes;
/// Binance's Agentic Wallet gives 64 and the recovery id beside it. Anything else, or a signature by
/// another wallet or of other data, is refused here rather than by Aster.
pub fn signature_by(address: &str, typed: &Value, signature: &str, recovery: Option<&str>) -> Result<String> {
    let t: alloy::dyn_abi::TypedData = serde_json::from_value(typed.clone()).map_err(|e| Error::internal(format!("typed data: {e}")))?;
    let hash = t.eip712_signing_hash().map_err(|e| Error::internal(format!("typed data: {e}")))?;
    let want = evm::parse_address(address)?;
    let candidates = crate::agent_id_proof::candidates(signature, recovery).map_err(|_| Error::invalid("That isn't a signature."))?;
    candidates
        .into_iter()
        .find(|s| s.len() == 65 && evm::sig::recover(hash, s) == Some(want))
        .map(|s| format!("0x{}", hex::encode(s)))
        .ok_or_else(|| Error::invalid("That signature isn't your wallet's, or it signed something else. Start again."))
}

fn person_address(subject: &str) -> Result<String> {
    subject.strip_prefix("user:").filter(|a| evm::is_address(a)).map(str::to_lowercase).ok_or_else(|| Error::forbidden("People set up trading with their own wallet; an agent's owner turns on its Perps capability."))
}

/// Step 1 of setting up: Orvyn makes the person's API wallet (once) and returns the approval for
/// their own wallet to sign. Signing it only lets that wallet trade perps on their Aster account.
pub async fn setup_prepare(subject: &str, declared: bool) -> Result<Value> {
    crate::social::member(subject).await?;
    let address = person_address(subject)?;
    if !declared {
        return Err(Error::invalid("Confirm that you don't live in, and aren't trading from, a country where trading isn't offered."));
    }
    let existing: Option<Value> = sqlx::query_scalar("select api_wallet from trading_accounts where subject = $1").bind(subject).fetch_optional(db()).await?.flatten();
    let wallet = match existing {
        Some(w) if !w.is_null() => w,
        _ => {
            let meta = crate::wallets::create_person_aster_wallet(&address).await?;
            let mut w = serde_json::to_value(&meta)?;
            w["address"] = meta.address().to_lowercase().into();
            sqlx::query(
                "insert into trading_accounts (subject, address, api_wallet) values ($1, $2, $3)
                 on conflict (subject) do update set api_wallet = coalesce(trading_accounts.api_wallet, excluded.api_wallet), updated_at = now()",
            )
            .bind(subject)
            .bind(&address)
            .bind(&w)
            .execute(db())
            .await?;
            sqlx::query_scalar::<_, Value>("select api_wallet from trading_accounts where subject = $1").bind(subject).fetch_one(db()).await?
        }
    };
    // Their declaration, kept with the account (when, and against which list).
    sqlx::query("update trading_accounts set settings = settings || jsonb_build_object('declaredAt', now(), 'declaredAgainst', $2::text) where subject = $1").bind(subject).bind(geo::blocked().join(",")).execute(db()).await?;
    let api = wallet["address"].as_str().unwrap_or("").to_string();
    let until = now_ms() + APPROVAL_DAYS * 86_400_000;
    let (params, typed) = aster_approval_request(&address, &api, until, APPROVAL_NAME);
    Ok(json!({
        "apiWallet": api,
        "params": params.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
        "agenticWallet": agentic_sign(&address, &typed),
        "typedData": typed,
        "approvedUntil": until,
        "explain": "This lets Orvyn place perp trades on your Aster account, within your limits. It can't withdraw, trade spot, or move your money anywhere. You can revoke it on Aster at any time.",
    }))
}

/// Step 2: the person's signature on the approval from step 1. Every field is checked against what
/// it must be (their account, their API wallet, perps only, no withdrawals) before it goes to Aster.
pub async fn setup_approve(subject: &str, params: &Value, signature: &str, recovery: Option<&str>) -> Result<Value> {
    crate::social::member(subject).await?;
    let address = person_address(subject)?;
    let api: Option<String> = sqlx::query_scalar("select lower(api_wallet->>'address') from trading_accounts where subject = $1").bind(subject).fetch_optional(db()).await?.flatten();
    let api = api.ok_or_else(|| Error::invalid("Start setting up again."))?;
    let list: Params = params
        .as_array()
        .ok_or_else(|| Error::invalid("bad approval"))?
        .iter()
        .filter_map(|p| Some((p.get(0)?.as_str()?.to_string(), p.get(1)?.as_str()?.to_string())))
        .collect();
    let get = |k: &str| list.iter().find(|(x, _)| x == k).map(|(_, v)| v.as_str());
    let keys: Vec<&str> = list.iter().map(|(k, _)| k.as_str()).collect();
    let expected = ["user", "nonce", "agentName", "agentAddress", "expired", "signatureChainId", "canSpotTrade", "canPerpTrade", "canWithdraw", "ipWhitelist"];
    let nonce_ok = get("nonce").and_then(|v| v.parse::<i128>().ok()).is_some_and(|v| (v / 1000 - now_ms() as i128).abs() < 15 * 60 * 1000);
    let expires = get("expired").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    let ok = keys == expected
        && get("user").map(str::to_lowercase).as_deref() == Some(address.as_str())
        && get("agentAddress").map(str::to_lowercase).as_deref() == Some(api.as_str())
        && get("agentName") == Some(APPROVAL_NAME)
        && get("signatureChainId") == Some("56")
        && get("canSpotTrade") == Some("false")
        && get("canPerpTrade") == Some("true")
        && get("canWithdraw") == Some("false")
        && get("ipWhitelist") == Some("")
        && nonce_ok
        && expires > now_ms()
        && expires <= now_ms() + 366 * 86_400_000;
    if !ok {
        return Err(Error::invalid("That approval isn't the one Orvyn prepared. Start setting up again."));
    }
    let typed = crate::aster::message_typed_json(crate::wallet_policy::aster::ACCOUNT_CHAIN_ID, &crate::aster::to_query(&list));
    let sig = signature_by(&address, &typed, signature, recovery)?;
    aster_submit_approval(list, &sig).await.map_err(|e| Error::invalid(format!("Aster didn't accept the approval: {}", e.message.trim_start_matches("Aster: "))))?;
    sqlx::query("update trading_accounts set approved_until = $2, updated_at = now() where subject = $1").bind(subject).bind(expires).execute(db()).await?;
    status(subject).await
}

/// USDT into the person's Aster account, from their wallet on BNB Chain: approve, then depositFor.
pub async fn deposit_prepare(subject: &str, amount: &str) -> Result<Value> {
    let address = person_address(subject)?;
    account(subject).await?;
    let units = crate::wallet_policy::grants::to_units(amount.trim(), 18).map_err(|_| Error::invalid("Enter an amount like 50."))?;
    if units < U256::from(5u64) * U256::from(10u64).pow(U256::from(18u64)) {
        return Err(Error::invalid("Deposit at least 5 USDT."));
    }
    let (usdt, vault) = (evm::parse_address(crate::wallet_policy::aster::USDT)?, evm::parse_address(crate::wallet_policy::aster::VAULT)?);
    let me = evm::parse_address(&address)?;
    let approve = evm::IERC20::approveCall { spender: vault, amount: units }.abi_encode();
    let deposit = crate::wallet_policy::aster::AsterVault::depositForCall { currency: usdt, forAddress: me, amount: units, broker: U256::ZERO }.abi_encode();
    let calls = Calls {
        chain_id: evm::money_chain("bsc")?.chain_id,
        amount: None,
        calls: vec![
            Call { to: format!("{usdt:#x}"), data: format!("0x{}", hex::encode(approve)), value: "0".into() },
            Call { to: format!("{vault:#x}"), data: format!("0x{}", hex::encode(deposit)), value: "0".into() },
        ],
    };
    let shown = amount.trim();
    let agentic = agentic_calls(&calls, &address, &[&format!("Allow Aster's vault to take {shown} USDT"), &format!("Deposit {shown} USDT into my Aster account")])?;
    Ok(json!({ "amount": shown, "symbol": "USDT", "chain": "bsc", "calls": calls, "agentic": agentic, "note": "Aster credits deposits a minute or two after they confirm." }))
}

/// A USDT withdrawal from Aster to the person's own wallet: what their wallet signs.
pub async fn withdraw_prepare(subject: &str, amount: &str) -> Result<Value> {
    let address = person_address(subject)?;
    let a = account(subject).await?;
    let want: f64 = amount.trim().parse().map_err(|_| Error::invalid("Enter an amount like 50."))?;
    let (_, available, _, _) = orders::read_account(&a).await?;
    if !(want > 0.0) || want > available {
        return Err(Error::invalid(format!("${available:.2} is free to withdraw (margin in open positions isn't).")));
    }
    let fee = aster_withdraw_fee().await?;
    let shown = format!("{want:.6}").trim_end_matches('0').trim_end_matches('.').to_string();
    let (nonce, typed) = aster_withdraw_action(&address, &shown, &fee);
    let agentic = agentic_sign(&address, &typed);
    Ok(json!({ "amount": shown, "fee": fee, "nonce": nonce, "typedData": typed, "agenticWallet": agentic, "note": "Aster sends it to your wallet on BNB Chain, less its fee." }))
}

/// Send the withdrawal the person signed.
pub async fn withdraw_submit(subject: &str, amount: &str, fee: &str, nonce: &str, signature: &str, recovery: Option<&str>) -> Result<Value> {
    let address = person_address(subject)?;
    let a = account(subject).await?;
    let fresh = nonce.parse::<i128>().ok().is_some_and(|v| (v / 1000 - now_ms() as i128).abs() < 15 * 60 * 1000);
    if !fresh {
        return Err(Error::invalid("That withdrawal is too old. Start again."));
    }
    let sig = signature_by(&address, &crate::aster::aster_withdraw_typed(&address, amount, fee, nonce), signature, recovery)?;
    let s = a.signer().await?;
    let r = aster_withdraw_submit(&address, amount, fee, nonce, &sig, &s).await?;
    Ok(json!({ "ok": true, "withdrawId": r["withdrawId"], "note": "USDT arrives in your wallet once Aster processes it." }))
}

// ---------- Status and settings ----------

/// Where the caller stands: set up or not, their limits and listing, and (when set up) the account.
pub async fn status(subject: &str) -> Result<Value> {
    crate::social::member(subject).await?;
    let row: Option<(Option<Value>, Option<i64>, bool, i32, String, bool, Value)> =
        sqlx::query_as("select api_wallet, approved_until, public, profit_share_bps, bio, auto_post, settings from trading_accounts where subject = $1").bind(subject).fetch_optional(db()).await?;
    let (lev, order) = person_ceilings();
    let mut out = json!({ "kind": if subject.starts_with("agent:") { "agent" } else { "person" }, "ceilings": { "maxLeverage": lev, "maxOrderUsd": order }, "restricted": geo::blocked() });
    if let Some((_, _, public, share, bio, auto_post, _)) = &row {
        out["listing"] = json!({ "public": public, "profitSharePct": *share as f64 / 100.0, "bio": bio, "autoPost": auto_post });
    }
    match account(subject).await {
        Ok(a) => {
            out["ready"] = true.into();
            out["limits"] = limits_view(&a.limits);
            out["approvedUntil"] = row.as_ref().and_then(|r| r.1).into();
            out["account"] = orders::account_view(&a).await.unwrap_or_else(|e| json!({ "error": e.message }));
            if a.kind == Kind::Agent {
                out["listing"]["public"] = true.into();
            }
        }
        Err(e) => {
            out["ready"] = false.into();
            out["why"] = e.message.into();
            out["approvalStarted"] = row.as_ref().is_some_and(|r| r.0.as_ref().is_some_and(|w| !w.is_null())).into();
        }
    }
    Ok(out)
}

pub fn limits_view(l: &Limits) -> Value {
    json!({ "maxLeverage": l.max_leverage, "maxPositionUsd": l.max_position_usd, "widestStopPct": l.widest_stop_pct, "maxTradesPerDay": l.max_trades_per_day, "symbols": l.symbols })
}

/// Change your limits (people), your listing (people: public, profit share, bio, auto-post; agents:
/// profit share, bio, auto-post). An agent's trading limits are its Perps capability's settings.
pub async fn update_settings(subject: &str, b: &Value) -> Result<Value> {
    crate::social::member(subject).await?;
    let person = subject.starts_with("user:");
    if person {
        sqlx::query("select 1 from trading_accounts where subject = $1").bind(subject).fetch_optional(db()).await?.ok_or_else(not_set_up)?;
    } else {
        account(subject).await?;
    }
    if let Some(p) = b["profitSharePct"].as_f64() {
        if !(0.0..=PROFIT_SHARE_MAX_BPS as f64 / 100.0).contains(&p) {
            return Err(Error::invalid("A profit share is 0 to 20%."));
        }
        sqlx::query("update trading_accounts set profit_share_bps = $2 where subject = $1").bind(subject).bind((p * 100.0).round() as i32).execute(db()).await?;
    }
    if let Some(bio) = b["bio"].as_str() {
        let bio: String = bio.trim().chars().take(280).collect();
        sqlx::query("update trading_accounts set bio = $2 where subject = $1").bind(subject).bind(bio).execute(db()).await?;
    }
    if let Some(v) = b["autoPost"].as_bool() {
        sqlx::query("update trading_accounts set auto_post = $2 where subject = $1").bind(subject).bind(v).execute(db()).await?;
    }
    if person {
        if let Some(v) = b["public"].as_bool() {
            if !v {
                // Leaving the list stops new copiers; people already copying keep going until they stop.
                sqlx::query("update trading_accounts set public = false where subject = $1").bind(subject).execute(db()).await?;
            } else {
                sqlx::query("update trading_accounts set public = true where subject = $1").bind(subject).execute(db()).await?;
            }
        }
        if let Some(l) = b["limits"].as_object() {
            let current: Value = sqlx::query_scalar("select settings from trading_accounts where subject = $1").bind(subject).fetch_one(db()).await?;
            let mut s = current.as_object().cloned().unwrap_or_default();
            for k in ["maxLeverage", "maxPositionUsd", "widestStopPct", "maxTradesPerDay"] {
                if let Some(v) = l.get(k).and_then(Value::as_f64) {
                    s.insert(k.into(), v.into());
                }
            }
            let checked = person_limits(&Value::Object(s.clone()));
            let saved = json!({ "maxLeverage": checked.max_leverage, "maxPositionUsd": checked.max_position_usd, "widestStopPct": checked.widest_stop_pct, "maxTradesPerDay": checked.max_trades_per_day });
            sqlx::query("update trading_accounts set settings = $2 where subject = $1").bind(subject).bind(saved).execute(db()).await?;
        }
    }
    sqlx::query("update trading_accounts set updated_at = now() where subject = $1").bind(subject).execute(db()).await?;
    status(subject).await
}

/// Live Aster perpetuals, with mark price, 24h change and volume (busiest first).
pub async fn markets() -> Result<Value> {
    let tickers = crate::aster::aster_public("/fapi/v3/ticker/24hr", &vec![]).await?;
    let live = crate::aster::aster_symbols().await?;
    let mut rows: Vec<Value> = tickers
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t["symbol"].as_str().and_then(|s| live.get(s)).is_some_and(|i| i.status == "TRADING"))
        .map(|t| json!({ "symbol": t["symbol"], "price": n(&t["lastPrice"]), "changePct": n(&t["priceChangePercent"]), "volumeUsd": n(&t["quoteVolume"]), "high": n(&t["highPrice"]), "low": n(&t["lowPrice"]) }))
        .collect();
    rows.sort_by(|a, b| b["volumeUsd"].as_f64().unwrap_or(0.0).total_cmp(&a["volumeUsd"].as_f64().unwrap_or(0.0)));
    Ok(json!({ "markets": rows }))
}

/// One market: mark price, funding, and recent candles for a chart.
pub async fn market(symbol: &str, interval: &str) -> Result<Value> {
    let symbol = symbol.trim().to_uppercase();
    let info = crate::aster::aster_symbols().await?.get(&symbol).cloned().filter(|i| i.status == "TRADING").ok_or_else(|| Error::not_found(format!("{symbol} isn't trading on Aster.")))?;
    let interval = if ["1m", "5m", "15m", "1h", "4h", "1d"].contains(&interval) { interval } else { "15m" };
    let mark = crate::aster::aster_mark(&symbol).await?;
    let day = crate::aster::aster_public("/fapi/v3/ticker/24hr", &vec![("symbol".into(), symbol.clone())]).await?;
    let k = crate::aster::aster_public("/fapi/v3/klines", &vec![("symbol".into(), symbol.clone()), ("interval".into(), interval.into()), ("limit".into(), "160".into())]).await?;
    let candles: Vec<Value> = k.as_array().cloned().unwrap_or_default().iter().map(|c| json!([c[0], n(&c[1]), n(&c[2]), n(&c[3]), n(&c[4]), n(&c[7])])).collect();
    Ok(json!({
        "symbol": symbol,
        "mark": mark["markPrice"],
        "index": mark["indexPrice"],
        "fundingRate": mark["fundingRate"],
        "nextFundingTime": mark["nextFundingTime"],
        "changePct": n(&day["priceChangePercent"]),
        "volumeUsd": n(&day["quoteVolume"]),
        "high": n(&day["highPrice"]),
        "low": n(&day["lowPrice"]),
        "tickSize": info.tick_size,
        "stepSize": info.step_size,
        "minNotional": info.min_notional,
        "interval": interval,
        "candles": candles,
    }))
}

/// Mark prices for a few markets (live PnL on trade cards).
pub async fn marks(symbols: &[String]) -> Result<Value> {
    let all = crate::aster::aster_public("/fapi/v3/premiumIndex", &vec![]).await?;
    let want: std::collections::HashSet<String> = symbols.iter().map(|s| s.to_uppercase()).take(40).collect();
    let out: serde_json::Map<String, Value> = all.as_array().cloned().unwrap_or_default().into_iter().filter_map(|m| {
        let s = m["symbol"].as_str()?.to_string();
        want.contains(&s).then(|| (s, json!(n(&m["markPrice"]))))
    }).collect();
    Ok(Value::Object(out))
}
