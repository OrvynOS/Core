//! The chain table, RPC clients, token reads, units, and signature checks.
//!
//! Two lists, on purpose. `EVM_CHAINS` is where Orvyn runs (trading, hosting, jobs, the marketplace
//! and stakes): BNB Chain only. `MONEY_CHAINS` is where people and agents can also hold, receive and
//! send money (`crate::money`): BNB Chain, Ethereum and Base.
//!
//! Sending from an agent's wallet lives in `crate::wallets` (it goes through the wallet policy).

pub mod sig;

use std::sync::OnceLock;

use alloy::primitives::{Address, U256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::sol;

use crate::error::{Error, Result};

pub struct EvmChain {
    pub key: &'static str,
    pub label: &'static str,
    pub chain_id: u64,
    /// The public RPC when none is configured (viem's default for the chain).
    pub default_rpc: &'static str,
    pub kyber: &'static str,
    pub dexscreener: &'static str,
    pub geckoterminal: &'static str,
    /// GoPlus chain id.
    pub goplus: &'static str,
    pub native_symbol: &'static str,
    /// Wrapped native token.
    pub wrapped: &'static str,
    pub usdc: &'static str,
    /// Empty where there's no official USDT.
    pub usdt: &'static str,
    /// USDC's and USDT's decimals here.
    pub stable_decimals: u8,
    /// How many blocks a payment to Orvyn waits for (1: the block it's in).
    pub confirmations: u64,
    pub explorer: &'static str,
}

/// The address integrations use for the native coin.
pub const NATIVE: &str = "0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE";

pub const BSC: EvmChain = EvmChain {
    key: "bsc",
    label: "BNB Chain",
    chain_id: 56,
    default_rpc: "https://bsc.api.pocket.network",
    kyber: "bsc",
    dexscreener: "bsc",
    geckoterminal: "bsc",
    goplus: "56",
    native_symbol: "BNB",
    wrapped: "0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c",
    // Binance-Peg, both 18 decimals.
    usdc: "0x8ac76a51cc950d9822d68b83fe1ad97b32cd580d",
    usdt: "0x55d398326f99059ff775485246999027b3197955",
    stable_decimals: 18,
    confirmations: 1,
    explorer: "https://bscscan.com",
};

pub const ETHEREUM: EvmChain = EvmChain {
    key: "ethereum",
    label: "Ethereum",
    chain_id: 1,
    default_rpc: "https://ethereum-rpc.publicnode.com",
    kyber: "ethereum",
    dexscreener: "ethereum",
    geckoterminal: "eth",
    goplus: "1",
    native_symbol: "ETH",
    wrapped: "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",
    usdc: "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",
    usdt: "0xdac17f958d2ee523a2206206994597c13d831ec7",
    stable_decimals: 6,
    confirmations: 4,
    explorer: "https://etherscan.io",
};

pub const BASE: EvmChain = EvmChain {
    key: "base",
    label: "Base",
    chain_id: 8453,
    default_rpc: "https://base-rpc.publicnode.com",
    kyber: "base",
    dexscreener: "base",
    geckoterminal: "base",
    goplus: "8453",
    native_symbol: "ETH",
    wrapped: "0x4200000000000000000000000000000000000006",
    usdc: "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913",
    usdt: "",
    stable_decimals: 6,
    confirmations: 10,
    explorer: "https://basescan.org",
};

/// Where Orvyn runs.
pub const EVM_CHAINS: &[&EvmChain] = &[&BSC];

/// Where money can be held, received and sent. Nothing else happens on the others.
pub const MONEY_CHAINS: &[&EvmChain] = &[&BSC];

pub fn money_chain(key: &str) -> Result<&'static EvmChain> {
    MONEY_CHAINS.iter().copied().find(|c| c.key == key).ok_or_else(|| Error::invalid(format!("Unknown network: {key}")))
}

pub fn money_chain_by_id(chain_id: u64) -> Option<&'static EvmChain> {
    MONEY_CHAINS.iter().copied().find(|c| c.chain_id == chain_id)
}

pub fn evm_chain(key: &str) -> Result<&'static EvmChain> {
    EVM_CHAINS
        .iter()
        .copied()
        .find(|c| c.key == key)
        .ok_or_else(|| Error::invalid(format!("Unsupported chain: {key}. Orvyn runs on BNB Chain (\"bsc\").")))
}

pub fn is_address(value: &str) -> bool {
    crate::env::is_address(value)
}

pub fn parse_address(value: &str) -> Result<Address> {
    if !is_address(value) {
        return Err(Error::invalid(format!("not an address: {value}")));
    }
    value.parse().map_err(|_| Error::invalid(format!("not an address: {value}")))
}

/// BNB, WBNB and the stablecoins: tokens that don't need a security screen.
pub fn is_base_asset(chain: &EvmChain, token: &str) -> bool {
    [NATIVE, chain.wrapped, chain.usdc, chain.usdt].iter().any(|t| t.eq_ignore_ascii_case(token))
}

/// The RPC for a chain: EVM_RPC_<KEY>, then (BSC) BSC_RPC_URL, then the public default.
pub fn rpc_url(chain_key: &str) -> String {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    var(&format!("EVM_RPC_{}", chain_key.to_uppercase()))
        .or_else(|| if chain_key == "bsc" { crate::env::env().bsc_rpc_url.clone() } else { None })
        .unwrap_or_else(|| money_chain(chain_key).map(|c| c.default_rpc.to_string()).unwrap_or_default())
}

/// A read client for the chain (cached).
pub fn provider(chain_key: &str) -> Result<DynProvider> {
    static PROVIDERS: [OnceLock<DynProvider>; MONEY_CHAINS.len()] = [const { OnceLock::new() }; MONEY_CHAINS.len()];
    money_chain(chain_key)?;
    let i = MONEY_CHAINS.iter().position(|c| c.key == chain_key).unwrap_or(0);
    let make = || {
        let url = rpc_url(chain_key).parse().expect("RPC URL");
        ProviderBuilder::new().connect_http(url).erased()
    };
    Ok(PROVIDERS[i].get_or_init(make).clone())
}

/// The BNB Chain read client.
pub fn bsc() -> DynProvider {
    provider("bsc").expect("bsc")
}

/// A BNB Chain client for event logs (eth_getLogs): BSC_LOGS_RPC_URL, else PublicNode when the main
/// RPC is one that's poor at logs, else the main RPC. BNB Chain's own public nodes (bsc-dataseed)
/// refuse eth_getLogs for any range, and Pocket's nodes differ (some allow only 500 blocks), while
/// PublicNode takes 5,000-block ranges reliably.
pub fn bsc_logs() -> DynProvider {
    static LOGS: OnceLock<DynProvider> = OnceLock::new();
    LOGS.get_or_init(|| {
        let main = rpc_url("bsc");
        let url = std::env::var("BSC_LOGS_RPC_URL").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| {
            if main.contains("bsc-dataseed") || main.contains("pocket.network") || main.is_empty() { "https://bsc-rpc.publicnode.com".to_string() } else { main.clone() }
        });
        ProviderBuilder::new().connect_http(url.trim().parse().expect("BSC logs RPC URL")).erased()
    })
    .clone()
}

sol! {
    #[sol(rpc)]
    interface IERC20 {
        function balanceOf(address owner) external view returns (uint256);
        function decimals() external view returns (uint8);
        function allowance(address owner, address spender) external view returns (uint256);
        function approve(address spender, uint256 amount) external returns (bool);
        function transfer(address to, uint256 amount) external returns (bool);
        function symbol() external view returns (string);
        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

pub fn rpc_error(e: impl std::fmt::Display) -> Error {
    Error::internal(format!("Network RPC: {e}"))
}

pub async fn bnb_balance(address: &str) -> Result<U256> {
    bsc().get_balance(parse_address(address)?).await.map_err(rpc_error)
}

pub async fn erc20_balance(token: &str, owner: &str) -> Result<U256> {
    IERC20::new(parse_address(token)?, bsc()).balanceOf(parse_address(owner)?).call().await.map_err(rpc_error)
}

pub async fn token_balance(chain_key: &str, token: &str, owner: &str) -> Result<U256> {
    let p = provider(chain_key)?;
    if token.eq_ignore_ascii_case(NATIVE) {
        return p.get_balance(parse_address(owner)?).await.map_err(rpc_error);
    }
    IERC20::new(parse_address(token)?, p).balanceOf(parse_address(owner)?).call().await.map_err(rpc_error)
}

pub async fn token_decimals(chain_key: &str, token: &str) -> Result<u8> {
    if token.eq_ignore_ascii_case(NATIVE) {
        return Ok(18);
    }
    IERC20::new(parse_address(token)?, provider(chain_key)?).decimals().call().await.map_err(rpc_error)
}

/// `amount` in whole units → base units (6 decimal places kept, as the TypeScript core does).
pub fn to_units(amount: f64, decimals: u8) -> U256 {
    let micros = (amount * 1e6).floor().max(0.0) as u128;
    U256::from(micros) * U256::from(10).pow(U256::from(decimals)) / U256::from(1_000_000u64)
}

/// Base units → whole units (as a float).
pub fn from_units(raw: U256, decimals: u8) -> f64 {
    raw.to_string().parse::<f64>().unwrap_or(f64::MAX) / 10f64.powi(decimals as i32)
}

/// BNB → wei (18 decimal places, as viem's parseEther(bnb.toFixed(18))).
pub fn to_wei(bnb: f64) -> U256 {
    alloy::primitives::utils::parse_ether(&format!("{bnb:.18}")).unwrap_or_default()
}

/// wei → BNB.
pub fn to_bnb(wei: U256) -> f64 {
    alloy::primitives::utils::format_ether(wei).parse().unwrap_or(0.0)
}

/// Upper bound on the gas a plain native transfer costs right now (with 2x headroom).
pub async fn native_transfer_cost(chain_key: &str) -> Result<U256> {
    let price = provider(chain_key)?.get_gas_price().await.map_err(rpc_error)?;
    Ok(U256::from(21_000u64) * U256::from(price) * U256::from(2u8))
}
