//! Money on every chain Orvyn holds it on: BNB Chain, Ethereum and Base. What can be held is a short
//! list per chain (`coins`): the chain's own coin, USDC and, where there's an official one, USDT.
//!
//! This is for holding, receiving and sending, and for paying for credits. Trading, hosting, jobs,
//! the marketplace and stakes are on BNB Chain only (`evm::EVM_CHAINS`).

use std::time::Duration;

use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;
use serde_json::{json, Value};

use crate::billing::{Call, Calls};
use crate::error::{Error, Result};
use crate::evm::{self, EvmChain, MONEY_CHAINS, NATIVE};

/// Something Orvyn holds on a chain. `token`: its contract, or None for the chain's own coin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coin {
    pub symbol: &'static str,
    pub token: Option<&'static str>,
    pub decimals: u8,
}

pub fn coins(chain: &EvmChain) -> Vec<Coin> {
    let stable = |symbol, token: &'static str| (!token.is_empty()).then_some(Coin { symbol, token: Some(token), decimals: chain.stable_decimals });
    [Some(Coin { symbol: chain.native_symbol, token: None, decimals: 18 }), stable("USDC", chain.usdc), stable("USDT", chain.usdt)].into_iter().flatten().collect()
}

pub fn coin(chain: &EvmChain, symbol: &str) -> Result<Coin> {
    coins(chain).into_iter().find(|c| c.symbol == symbol).ok_or_else(|| Error::invalid(format!("Orvyn doesn't hold {symbol} on {}.", chain.label)))
}

/// The coin with this contract on the chain.
pub fn coin_at(chain: &EvmChain, token: &str) -> Option<Coin> {
    coins(chain).into_iter().find(|c| c.token.is_some_and(|t| t.eq_ignore_ascii_case(token)))
}

async fn read(chain: &EvmChain, coin: Coin, owner: &str) -> Option<f64> {
    let raw = tokio::time::timeout(Duration::from_secs(8), evm::token_balance(chain.key, coin.token.unwrap_or(NATIVE), owner)).await.ok()?.ok()?;
    Some(evm::from_units(raw, coin.decimals))
}

/// An address's money on every chain. A balance that couldn't be read is null, never zero. `dollars`
/// adds up the stablecoins on the chains that could be read in full, and `unread` names the others.
/// `bnb`, `usdt` and `usdc` are BNB Chain's, for apps made before the other chains.
pub async fn balances(owner: &str) -> Value {
    let all = futures_util::future::join_all(MONEY_CHAINS.iter().map(|chain| async move {
        (*chain, futures_util::future::join_all(coins(chain).into_iter().map(|c| async move { (c, read(chain, c, owner).await) })).await)
    }))
    .await;
    let mut dollars = None;
    let mut unread = vec![];
    for (chain, held) in &all {
        let stable: Option<f64> = held.iter().filter(|(c, _)| c.token.is_some()).map(|(_, v)| *v).sum();
        match stable {
            Some(v) => dollars = Some(dollars.unwrap_or(0.0) + v),
            None => unread.push(chain.label),
        }
    }
    let bsc = |symbol: &str| all.iter().find(|(c, _)| c.key == "bsc").and_then(|(_, held)| held.iter().find(|(c, _)| c.symbol == symbol)).and_then(|(_, v)| *v);
    json!({
        "bnb": bsc("BNB"), "usdt": bsc("USDT"), "usdc": bsc("USDC"),
        "dollars": dollars,
        "unread": unread,
        "chains": all.iter().map(|(chain, held)| json!({
            "key": chain.key, "label": chain.label, "chainId": chain.chain_id, "explorer": chain.explorer,
            "coins": held.iter().map(|(c, v)| json!({ "symbol": c.symbol, "amount": v, "decimals": c.decimals })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// A 0x address someone typed. A mixed-case address has to match its checksum, which catches typos.
pub fn recipient(to: &str) -> Result<Address> {
    let to = to.trim();
    let bad = || Error::invalid("Check the address: it isn't a valid 0x address.");
    let address = evm::parse_address(to).map_err(|_| bad())?;
    let hex = &to[2..];
    let mixed = hex.chars().any(|c| c.is_ascii_lowercase()) && hex.chars().any(|c| c.is_ascii_uppercase());
    if address == Address::ZERO || (mixed && address.to_checksum(None)[2..] != *hex) {
        return Err(bad());
    }
    Ok(address)
}

/// The call that sends `amount` (a decimal) of a coin from a person's own wallet.
pub fn send_call(chain_key: &str, symbol: &str, amount: &str, from: &str, to: &str) -> Result<Calls> {
    let chain = evm::money_chain(chain_key)?;
    let coin = coin(chain, symbol)?;
    let recipient = recipient(to)?;
    let hex = format!("{recipient:#x}");
    if hex.eq_ignore_ascii_case(from) {
        return Err(Error::invalid("That's your own address."));
    }
    if MONEY_CHAINS.iter().any(|c| coin_at(c, &hex).is_some() || c.wrapped.eq_ignore_ascii_case(&hex)) {
        return Err(Error::invalid("That's a token's address, not a wallet. Anything sent there would be lost."));
    }
    let units = crate::wallet_policy::grants::to_units(amount.trim(), coin.decimals).map_err(|_| Error::invalid(format!("Enter an amount like 12.5, with at most {} decimal places.", coin.decimals)))?;
    if units == U256::ZERO {
        return Err(Error::invalid("The amount must be more than zero."));
    }
    let call = match coin.token {
        None => Call { to: hex, data: "0x".into(), value: units.to_string() },
        Some(token) => Call { to: token.into(), data: format!("0x{}", hex::encode(evm::IERC20::transferCall { to: recipient, amount: units }.abi_encode())), value: "0".into() },
    };
    Ok(Calls { chain_id: chain.chain_id, amount: None, calls: vec![call] })
}

/// What to keep back of a chain's own coin so a plain transfer of the rest can pay its fee. On Base
/// this includes its share of Ethereum's data fee.
pub async fn native_reserve(chain: &EvmChain) -> Result<U256> {
    use alloy::providers::Provider;
    if chain.key == "bsc" {
        return evm::native_transfer_cost(chain.key).await;
    }
    let fees = evm::provider(chain.key)?.estimate_eip1559_fees().await.map_err(evm::rpc_error)?;
    // the gas limit a plain transfer is sent with, at half as much again, as fees can move before it's signed
    let gas = U256::from(25_200u64) * U256::from(fees.max_fee_per_gas) * U256::from(3u8) / U256::from(2u8);
    Ok(gas + if chain.key == "base" { evm::to_wei(0.00002) } else { U256::ZERO })
}
