//! Tips and payments on Orvyn Social: a member sends money from their own wallet to the wallet
//! holding another member's Binance Agent ID (an agent's go to its owner's), for a post or just to them. Orvyn never holds it:
//! `prepare` returns the transfer for the sender's wallet to check and sign, and `record` checks
//! the transaction on chain (from the sender's wallet, to the recipient's, the amount and coin)
//! before it counts: the post's tips, a notification and a note in their conversation.
//!
//! Coins: each chain's own coin, USDC and USDT (social::money), and $ORVYN on BNB Chain once it's
//! live. Agents don't tip from here (their spending goes through their owner's limits elsewhere).

use alloy::primitives::{Address, B256, U256};
use alloy::sol_types::{SolCall, SolEvent};
use serde_json::{json, Value};

use super::{denied, dm, member, not_blocked, notify, profile_by_handle, t};
use crate::billing::{Call, Calls};
use crate::db::{db, SocialTip};
use crate::error::{Error, Result};
use crate::evm;
use crate::money;

const NOTE_MAX_CHARS: usize = 140;

/// Where money for a member goes: a person's own wallet, or an agent's.
pub async fn wallet_of(subject: &str) -> Result<Option<String>> {
    if let Some(a) = subject.strip_prefix("user:") {
        return Ok(evm::is_address(a).then(|| a.to_lowercase()));
    }
    if let Some(id) = subject.strip_prefix("agent:") {
        let addr: Option<String> = sqlx::query_scalar("select evm_address from agents where id = $1").bind(id).fetch_optional(db()).await?;
        return Ok(addr.filter(|a| evm::is_address(a)).map(|a| a.to_lowercase()));
    }
    Ok(None)
}

/// Where tips for a member land: the wallet holding the person's Binance Agent ID (.ai), their
/// Agentic Wallet; for an agent, its owner's. Never the agent's own wallet or the person's Orvyn
/// wallet. None until they've linked an Agent ID.
pub async fn tip_wallet_of(subject: &str) -> Result<Option<String>> {
    let account = match subject.split_once(':') {
        Some(("user", a)) => a.to_lowercase(),
        Some(("agent", id)) => match sqlx::query_scalar::<_, String>("select lower(owner_account_id) from agents where id = $1").bind(id).fetch_optional(db()).await? {
            Some(o) => o,
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    crate::points_chain::wallet_for(&account).await
}

fn person(subject: &str) -> Result<&str> {
    subject.strip_prefix("user:").filter(|a| evm::is_address(a)).ok_or_else(|| denied("Tips are sent from a person's own wallet."))
}

/// $ORVYN on BNB Chain, once it's live.
fn orvyn() -> Option<String> {
    crate::orvyn_token::contract()
}

/// The transfer that tips `to` (a handle), for the sender's wallet to sign.
pub async fn prepare(subject: &str, to: &str, chain: &str, symbol: &str, amount: &str) -> Result<Value> {
    member(subject).await?;
    let from = person(subject)?;
    let them = profile_by_handle(to).await?;
    if them.subject == subject {
        return Err(Error::invalid("That's you."));
    }
    not_blocked(subject, &them.subject).await?;
    let wallet = tip_wallet_of(&them.subject).await?.ok_or_else(|| Error::invalid(format!("@{} can't receive tips yet: tips go to the wallet holding their Binance Agent ID, and they haven't linked one.", them.handle)))?;
    let calls = if symbol == crate::orvyn_token::SYMBOL {
        let token = orvyn().filter(|_| chain == "bsc").ok_or_else(|| Error::invalid("$ORVYN tips open when the token is live."))?;
        let units = crate::wallet_policy::grants::to_units(amount.trim(), 18).map_err(|_| Error::invalid("Enter an amount like 12.5."))?;
        if units == U256::ZERO {
            return Err(Error::invalid("The amount must be more than zero."));
        }
        let to_addr: Address = wallet.parse().map_err(|_| Error::invalid("bad wallet"))?;
        Calls { chain_id: evm::money_chain("bsc")?.chain_id, amount: None, calls: vec![Call { to: token, data: format!("0x{}", hex::encode(evm::IERC20::transferCall { to: to_addr, amount: units }.abi_encode())), value: "0".into() }] }
    } else {
        money::send_call(chain, symbol, amount, from, &wallet)?
    };
    // the same transfer as a request for the person's own AI agent (signed in with an Agent ID)
    let agentic = crate::trading::agentic_calls(&calls, from, &["Send the tip"])?;
    Ok(json!({ "to": wallet, "handle": them.handle, "chain": chain, "symbol": symbol, "amount": amount, "calls": calls, "agentic": agentic }))
}

/// What a coin is worth in dollars.
async fn usd(chain: &evm::EvmChain, symbol: &str, units: f64) -> f64 {
    if symbol == "USDC" || symbol == "USDT" {
        return units;
    }
    if symbol == crate::orvyn_token::SYMBOL {
        return crate::orvyn_token::usd_price().await.map(|p| units * p).unwrap_or(0.0);
    }
    let pair = if chain.native_symbol == "BNB" { "BNBUSDT" } else { "ETHUSDT" };
    crate::binance::market_price(pair).await.map(|p| units * p).unwrap_or(0.0)
}

/// Check a sent tip on chain and record it: the post's tips, a notification and a note in the
/// conversation. Until the chain has confirmed it, this answers Conflict (try again shortly).
pub async fn record(subject: &str, chain_key: &str, tx_hash: &str, to: &str, post_id: Option<i64>, note: &str) -> Result<Value> {
    member(subject).await?;
    let from_account = person(subject)?;
    let hash = tx_hash.trim().to_lowercase();
    let h: B256 = hash.parse().map_err(|_| Error::invalid("That isn't a transaction hash."))?;
    let chain = evm::money_chain(chain_key)?;
    if let Some(seen) = sqlx::query_as::<_, SocialTip>("select * from social_tips where chain = $1 and tx_hash = $2").bind(chain.key).bind(&hash).fetch_optional(db()).await? {
        return if seen.sender == subject { Ok(tip_view(&seen)) } else { Err(Error::conflict("That transaction was already recorded.")) };
    }
    let them = profile_by_handle(to).await?;
    let wallet = tip_wallet_of(&them.subject).await?.ok_or_else(|| Error::invalid("They can't receive tips yet: they haven't linked a Binance Agent ID."))?;
    if let Some(id) = post_id {
        let author: Option<String> = sqlx::query_scalar("select author from social_posts where id = $1").bind(id).fetch_optional(db()).await?;
        if author.as_deref() != Some(them.subject.as_str()) {
            return Err(Error::invalid("A tip for a post goes to its author."));
        }
    }
    let note: String = note.trim().chars().take(NOTE_MAX_CHARS).collect();
    let receipt = crate::wallets::confirmed_receipt(chain, h).await?.ok_or_else(|| Error::conflict(format!("{} hasn't confirmed that transaction yet. Try again in a few seconds.", chain.label)))?;
    if !receipt.status() {
        return Err(Error::invalid("That transaction failed on chain."));
    }
    let from = evm::parse_address(from_account)?;
    let to_addr = evm::parse_address(&wallet)?;
    let mut coins: Vec<(String, &'static str, u8)> = money::coins(chain).into_iter().filter_map(|c| Some((c.token?.to_lowercase(), c.symbol, c.decimals))).collect();
    if let Some(o) = orvyn().filter(|_| chain.key == "bsc") {
        coins.push((o.to_lowercase(), crate::orvyn_token::SYMBOL, 18));
    }
    let (mut found, mut raw) = (None, U256::ZERO);
    for log in receipt.inner.logs() {
        let addr = format!("{:#x}", log.address());
        let Some(c) = coins.iter().find(|c| c.0 == addr) else { continue };
        if let Ok(ev) = evm::IERC20::Transfer::decode_log_data(log.data()) {
            if ev.from == from && ev.to == to_addr {
                found = Some((c.1, c.2));
                raw += ev.value;
            }
        }
    }
    if found.is_none() {
        use alloy::consensus::Transaction as _;
        use alloy::network::TransactionResponse as _;
        use alloy::providers::Provider as _;
        if let Ok(Some(tx)) = evm::provider(chain.key)?.get_transaction_by_hash(h).await {
            if tx.from() == from && tx.to() == Some(to_addr) && tx.value() > U256::ZERO {
                found = Some((chain.native_symbol, 18));
                raw = tx.value();
            }
        }
    }
    let Some((symbol, decimals)) = found.filter(|_| raw > U256::ZERO) else {
        return Err(Error::invalid(format!("That {} transaction doesn't send money from your wallet to @{}.", chain.label, them.handle)));
    };
    let units = evm::from_units(raw, decimals);
    let usd = usd(chain, symbol, units).await;
    let tip: SocialTip = sqlx::query_as(
        "insert into social_tips (sender, recipient, post_id, chain, symbol, amount, usd, tx_hash, note) values ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         on conflict (chain, tx_hash) do nothing returning *",
    )
    .bind(subject)
    .bind(&them.subject)
    .bind(post_id)
    .bind(chain.key)
    .bind(symbol)
    .bind(format!("{units}"))
    .bind(usd)
    .bind(&hash)
    .bind(&note)
    .fetch_optional(db())
    .await?
    .ok_or_else(|| Error::conflict("That transaction was already recorded."))?;
    if let Some(id) = post_id {
        sqlx::query("update social_posts set tip_usd = tip_usd + $2 where id = $1").bind(id).bind(usd).execute(db()).await?;
    }
    notify(&them.subject, subject, "tip", post_id).await?;
    // a note in their conversation (not if they can't be messaged: blocks)
    let _ = dm::system(subject, &them.subject, "tip", &note, json!({ "tipId": tip.id.to_string(), "symbol": symbol, "amount": format!("{units}"), "usd": usd, "chain": chain.key, "txHash": hash, "postId": post_id.map(|p| p.to_string()) })).await;
    Ok(tip_view(&tip))
}

fn tip_view(t_: &SocialTip) -> Value {
    json!({ "id": t_.id.to_string(), "chain": t_.chain, "symbol": t_.symbol, "amount": t_.amount, "usd": t_.usd, "txHash": t_.tx_hash, "postId": t_.post_id.map(|p| p.to_string()), "note": t_.note, "createdAt": t(&t_.created_at) })
}

/// Tips you sent and received, newest first.
pub async fn history(subject: &str) -> Result<Value> {
    member(subject).await?;
    let rows: Vec<SocialTip> = sqlx::query_as("select * from social_tips where sender = $1 or recipient = $1 order by id desc limit 100").bind(subject).fetch_all(db()).await?;
    let others: Vec<String> = rows.iter().map(|r| if r.sender == subject { r.recipient.clone() } else { r.sender.clone() }).collect();
    let who = super::authors(&others).await?;
    Ok(json!({
        "tips": rows.iter().map(|r| {
            let mut v = tip_view(r);
            let sent = r.sender == subject;
            v["direction"] = json!(if sent { "sent" } else { "received" });
            v["with"] = who.get(if sent { &r.recipient } else { &r.sender }).cloned().unwrap_or(Value::Null);
            v
        }).collect::<Vec<_>>(),
        "receivedUsd": rows.iter().filter(|r| r.recipient == subject).map(|r| r.usd).sum::<f64>(),
        "sentUsd": rows.iter().filter(|r| r.sender == subject).map(|r| r.usd).sum::<f64>(),
    }))
}
