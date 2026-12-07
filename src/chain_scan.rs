//! Reading contract events from BNB Chain a range of blocks at a time, remembering where each reader
//! got to (`chain_cursors`). RPC providers cap how many blocks or logs one request may cover ("limit
//! exceeded", "range too large"): a refused range is halved and tried again, down to 25 blocks.
//!
//! Also the Agentic Wallet form of a contract call: Binance's `baw contract-call` commands that the
//! person's own AI agent runs from the wallet holding their Agent ID.

use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Log};
use serde_json::{json, Value};

use crate::db::db;
use crate::error::Result;
use crate::evm;

const START_RANGE: u64 = 2_000;
const MIN_RANGE: u64 = 25;
/// At most this many requests per reader per run, so one run never takes long.
const MAX_REQUESTS: usize = 40;

fn refused(e: &str) -> bool {
    let e = e.to_lowercase();
    ["limit", "range", "too many", "too large", "exceed", "-32005", "-32602", "timeout", "timed out"].iter().any(|k| e.contains(k))
}

/// The last block `name` has read, or None the first time.
pub async fn cursor(name: &str) -> Result<Option<u64>> {
    let b: Option<i64> = sqlx::query_scalar("select last_block from chain_cursors where name = $1").bind(name).fetch_optional(db()).await?;
    Ok(b.map(|b| b as u64))
}

pub async fn set_cursor(name: &str, block: u64) -> Result<()> {
    sqlx::query("insert into chain_cursors (name, last_block) values ($1, $2) on conflict (name) do update set last_block = greatest(chain_cursors.last_block, excluded.last_block), updated_at = now()")
        .bind(name)
        .bind(block as i64)
        .execute(db())
        .await?;
    Ok(())
}

/// Logs from `addresses` with any of `topics`, from where `name` left off (or `start`) up to `head`,
/// in order. Returns them with the block it got to; save that with `set_cursor` once they're stored.
pub async fn logs(name: &str, addresses: &[Address], topics: &[B256], start: u64, head: u64) -> Result<(Vec<Log>, u64)> {
    let first = cursor(name).await?.map(|b| b + 1).unwrap_or(start);
    let mut from = first;
    let mut reached = from.saturating_sub(1);
    let mut out = Vec::new();
    if addresses.is_empty() {
        return Ok((out, head));
    }
    let mut range = START_RANGE;
    for _ in 0..MAX_REQUESTS {
        if from > head {
            break;
        }
        let to = (from + range - 1).min(head);
        let filter = Filter::new().address(addresses.to_vec()).event_signature(topics.to_vec()).from_block(from).to_block(to);
        match evm::bsc_logs().get_logs(&filter).await {
            Ok(mut l) => {
                out.append(&mut l);
                reached = to;
                from = to + 1;
                range = (range * 2).min(START_RANGE);
            }
            Err(e) if refused(&e.to_string()) && range > MIN_RANGE => range = (range / 2).max(MIN_RANGE),
            // an error after some ranges were read keeps them; with none read, it's the caller's
            Err(e) if from == first => return Err(evm::rpc_error(e)),
            Err(_) => break,
        }
    }
    Ok((out, reached))
}

/// A contract call for the wallet that holds the person's Agent ID: the transaction, and the same as
/// `baw contract-call` commands for their own AI agent to run (Developer Mode on). `value` in wei.
pub fn agentic_call(to: Address, data: Vec<u8>, value: U256, from: Option<&str>, what: &str) -> Value {
    let hex = format!("0x{}", hex::encode(&data));
    let to = to.to_checksum(None);
    let from = from.and_then(|f| f.trim().parse::<Address>().ok()).map(|a| a.to_checksum(None));
    let from_arg = from.clone().unwrap_or_else(|| "<your Agentic Wallet's BNB Chain address, from baw wallet address>".into());
    json!({
        "what": what,
        "to": to,
        "from": from,
        "data": hex,
        "value": value.to_string(),
        "chainId": 56,
        "agenticWallet": {
            "needs": "Developer Mode on in the Binance App (Agentic Wallet > Settings > Developer Mode). --from must be the Agentic Wallet that holds your Agent ID (baw wallet address --json).",
            "preview": format!("baw contract-call preview --binanceChainId 56 --from {from_arg} --to {to} --value {value} --inputData {hex} --json"),
            "execute": "baw contract-call execute --requestId <requestId from preview> --json",
        },
    })
}
