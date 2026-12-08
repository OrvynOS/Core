//! Orvyn's own token launcher on BNB Chain (OrvynTokenLauncher), next to four.meme and Flap: tokens
//! paired with ORVYN on PancakeSwap V3 (1% tier), one-sided from a $3,000 market cap, 1,000,000,000
//! supply all in the pool, launched free by wallets holding a Binance Agent ID. The launcher keeps
//! every position; anyone can collect a pool's fees, 80% to the creator and 20% to Orvyn.
//!
//! It's switched off until its owner sets the ORVYN/WBNB and WBNB/USDC pools. Orvyn reads launches
//! into `launch_tokens` and builds each call for the person's Agentic Wallet.

use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Log;
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent};
use serde_json::{json, Value};

use crate::chain_scan::{self, agentic_call};
use crate::db::db;
use crate::error::{Error, Result};
use crate::evm;

sol! {
    #[sol(rpc)]
    interface ILauncher {
        function launch(string name, string symbol, string meta, address creator, bytes32 salt) external returns (address token, uint256 positionId);
        function collect(address token) external returns (uint256, uint256);
        function poke() external;
        function orvyn() external view returns (address);
        function paused() external view returns (bool);
        function startPriceInOrvynE18() external view returns (uint256);
        function usdPerWbnbE18() external view returns (uint256);
        function wbnbPerOrvynE18() external view returns (uint256);
        event Launched(address indexed token, address indexed creator, address indexed launcher, address pool, uint256 positionId, uint160 sqrtPriceX96, uint256 orvynPerTokenE18);
    }

    #[sol(rpc)]
    interface ILaunchToken {
        function name() external view returns (string);
        function symbol() external view returns (string);
        function meta() external view returns (string);
    }
}

pub fn launcher() -> Option<Address> {
    let v = std::env::var("ORVYN_TOKEN_LAUNCHER").unwrap_or_else(|_| "0xFAc2980CF14383E07E58f8750f668FB8e4D95ADA".into());
    let v = v.trim();
    if v.is_empty() || v == "off" { None } else { v.parse().ok() }
}

fn from_block() -> u64 {
    std::env::var("ORVYN_NFT_FROM_BLOCK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(138_015_000)
}

fn addr(a: Address) -> String {
    format!("{a:#x}")
}

/// Whether launching is on, and the start price if it is.
pub async fn status() -> Result<Value> {
    let Some(l) = launcher() else { return Ok(json!({ "address": null, "active": false })) };
    let c = ILauncher::new(l, evm::bsc());
    let orvyn = c.orvyn().call().await.map_err(evm::rpc_error)?;
    let paused = c.paused().call().await.map_err(evm::rpc_error)?;
    let active = orvyn != Address::ZERO && !paused;
    let mut v = json!({
        "address": addr(l),
        "active": active,
        "orvyn": (orvyn != Address::ZERO).then(|| addr(orvyn)),
        "paused": paused,
        "startMarketCapUsd": 3000,
        "supply": "1000000000",
        "feeTier": "1%",
        "creatorShare": 0.8,
        "note": if orvyn == Address::ZERO { "Switched off until ORVYN is live on PancakeSwap." } else if paused { "Paused." } else { "" },
    });
    if active {
        match c.startPriceInOrvynE18().call().await {
            Ok(p) => v["startPriceInOrvyn"] = json!(p.to_string()),
            // the 30-minute average needs a poke and half an hour, or is still warming up
            Err(e) => v["priceNote"] = json!(if e.to_string().contains("Stale") || e.to_string().contains("0x") { "ORVYN's 30-minute average price is being refreshed. Launches open again within 30 minutes." } else { "" }),
        }
    }
    let tokens: Vec<(String, String, String, String, String, String, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("select token, creator, launcher, pool, name, symbol, created_at from launch_tokens order by created_at desc limit 100").fetch_all(db()).await?;
    v["tokens"] = json!(tokens
        .into_iter()
        .map(|(token, creator, by, pool, name, symbol, at)| json!({ "token": token, "creator": creator, "launcher": by, "pool": pool, "name": name, "symbol": symbol, "launchedAt": crate::public::iso(at) }))
        .collect::<Vec<_>>());
    Ok(v)
}

/// The launch call, for the wallet holding the person's Agent ID. `creator`: who gets 80% of fees
/// (empty: that wallet).
pub async fn launch_call(account: &str, name: &str, symbol: &str, meta: &str, creator: &str) -> Result<Value> {
    let l = launcher().ok_or_else(|| Error::unavailable("Orvyn's token launcher isn't on chain."))?;
    let wallet = crate::points_chain::wallet_for(account).await?.ok_or_else(|| Error::forbidden("Link your Binance Agent ID first: only the wallet that holds it can launch."))?;
    let (name, symbol, meta) = (name.trim(), symbol.trim(), meta.trim());
    if name.is_empty() || name.len() > 32 || symbol.is_empty() || symbol.len() > 12 || meta.len() > 256 {
        return Err(Error::invalid("A name (up to 32 bytes), a symbol (up to 12) and an optional link (up to 256)."));
    }
    let st = status().await?;
    if !st["active"].as_bool().unwrap_or(false) {
        return Err(Error::unavailable("Orvyn's token launcher opens once ORVYN is live on PancakeSwap."));
    }
    let creator = match creator.trim() {
        "" => Address::ZERO,
        c => c.parse().map_err(|_| Error::invalid("creator: a BNB Chain address, 0x…"))?,
    };
    let salt = B256::from(rand::random::<[u8; 32]>());
    let data = ILauncher::launchCall { name: name.into(), symbol: symbol.into(), meta: meta.into(), creator, salt }.abi_encode();
    Ok(agentic_call(l, data, U256::ZERO, Some(&wallet), &format!("Launch {symbol} on Orvyn (free; it starts at a $3,000 market cap against ORVYN)")))
}

/// Launch an agent's token on Orvyn's launcher, from its owner's Agentic Wallet (the launcher needs
/// an Agent ID; the agent's wallet has none). The agent is the creator: 80% of trading fees are its.
pub async fn agent_launch_call(account: &str, agent: &crate::db::Agent) -> Result<Value> {
    if !agent.owner_account_id.eq_ignore_ascii_case(account) {
        return Err(Error::forbidden("Only the agent's owner can launch its token."));
    }
    if agent.token_address.is_some() {
        return Err(Error::conflict("This agent already has a token."));
    }
    sqlx::query("update agents set launchpad = 'orvyn', tax = null where id = $1 and token_address is null").bind(&agent.id).execute(db()).await?;
    let page = agent.handle.as_ref().map(|h| format!("https://{h}.{}", crate::env::env().orvyn_mail_domain)).unwrap_or_default();
    let mut v = launch_call(account, &crate::launchpad::token_name(&agent.name), &agent.symbol, &page, &agent.evm_address).await?;
    v["what"] = json!(format!("Launch ${} on Orvyn for {} (free; it starts at a $3,000 market cap against ORVYN, and 80% of its trading fees go to the agent)", agent.symbol, agent.name));
    Ok(v)
}

/// Collect a launched token's pool fees (anyone can; 80% to its creator, 20% to Orvyn).
pub async fn collect_call(account: &str, token: &str) -> Result<Value> {
    let l = launcher().ok_or_else(|| Error::unavailable("Orvyn's token launcher isn't on chain."))?;
    let wallet = crate::points_chain::wallet_for(account).await?;
    let t: Address = token.trim().parse().map_err(|_| Error::invalid("token: a BNB Chain address, 0x…"))?;
    Ok(agentic_call(l, ILauncher::collectCall { token: t }.abi_encode(), U256::ZERO, wallet.as_deref(), "Collect the pool's trading fees (80% to the creator)"))
}

/// Store one launch (from `sync`, `record_tx` or a test).
pub async fn ingest(log: &Log) -> Result<bool> {
    if log.topic0().copied() != Some(ILauncher::Launched::SIGNATURE_HASH) {
        return Ok(false);
    }
    let e = ILauncher::Launched::decode_log_data(log.data()).map_err(|e| Error::internal(format!("Launched: {e}")))?;
    let t = ILaunchToken::new(e.token, evm::bsc());
    let name = t.name().call().await.unwrap_or_default();
    let symbol = t.symbol().call().await.unwrap_or_default();
    let meta = t.meta().call().await.unwrap_or_default();
    let n = sqlx::query(
        "insert into launch_tokens (token, creator, launcher, pool, position_id, name, symbol, meta, orvyn_per_token, block, tx) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) on conflict (token) do nothing",
    )
    .bind(addr(e.token))
    .bind(addr(e.creator))
    .bind(addr(e.launcher))
    .bind(addr(e.pool))
    .bind(e.positionId.to_string())
    .bind(name)
    .bind(symbol)
    .bind(meta)
    .bind(e.orvynPerTokenE18.to_string())
    .bind(log.block_number.unwrap_or(0) as i64)
    .bind(log.transaction_hash.map(|h| format!("{h:#x}")).unwrap_or_default())
    .execute(db())
    .await?;
    if n.rows_affected() > 0 {
        // a launch naming an agent as creator is that agent's token
        let agent: Option<(String, String)> = sqlx::query_as(
            "update agents set token_address = $2, launch_tx = $3, launchpad = 'orvyn', graduated = true, status_detail = null
             where lower(evm_address) = $1 and token_address is null returning id, symbol",
        )
        .bind(addr(e.creator))
        .bind(addr(e.token))
        .bind(log.transaction_hash.map(|h| format!("{h:#x}")).unwrap_or_default())
        .fetch_optional(db())
        .await?;
        if let Some((id, symbol)) = agent {
            let _ = crate::db::log_agent(&id, crate::db::AgentLogKind::Launch, &format!("${symbol} launched on Orvyn's launcher, paired with ORVYN on PancakeSwap. 80% of its trading fees are the agent's.")).await;
        }
    }
    Ok(n.rows_affected() > 0)
}

/// Read new launches (every minute).
pub async fn sync() -> Result<usize> {
    let Some(l) = launcher() else { return Ok(0) };
    let head = evm::bsc().get_block_number().await.map_err(evm::rpc_error)?;
    let (logs, reached) = chain_scan::logs("launcher", &[l], &[ILauncher::Launched::SIGNATURE_HASH], from_block(), head).await?;
    let mut seen = 0;
    for log in &logs {
        seen += ingest(log).await? as usize;
    }
    chain_scan::set_cursor("launcher", reached).await?;
    Ok(seen)
}

pub async fn record_tx(hash: &str) -> Result<Value> {
    let l = launcher().ok_or_else(|| Error::unavailable("Orvyn's token launcher isn't on chain."))?;
    let h: B256 = hash.trim().parse().map_err(|_| Error::invalid("txHash: the transaction hash, 0x…"))?;
    let receipt = evm::bsc().get_transaction_receipt(h).await.map_err(evm::rpc_error)?.ok_or_else(|| Error::not_found("That transaction isn't on BNB Chain yet. Try again in a few seconds."))?;
    let mut found = 0;
    for log in receipt.inner.logs() {
        if log.address() == l && ingest(log).await? {
            found += 1;
        }
    }
    Ok(json!({ "recorded": found }))
}
