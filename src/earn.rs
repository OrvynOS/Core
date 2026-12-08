//! Orvyn Earn: people lend USDT, USDC or BNB on BNB Chain through three lending markets, from their
//! own wallet: **Aave v3** (its BNB Chain pool), **Venus** (its core pool) and **Lista** (Gauntlet's
//! vaults on Lista's lending, ERC-4626). Orvyn never holds the money, charges no fee and has no
//! contract of its own here: it builds the calls, the person's wallet signs them, and what they get
//! back (aTokens, vTokens or vault shares) and what they withdraw can only go to that same wallet.
//!
//! - Only the markets in `MARKETS`, every address checked on chain (2026-12-08). Deposits are open
//!   unless a market's id is in ORVYN_EARN_CLOSED, and need the person to have accepted the risks
//!   and their total to stay within ORVYN_EARN_LIMIT_USD (1000 by default). Orvyn's limit can't
//!   stop someone using a market directly.
//! - Withdrawals are never closed: they don't depend on those settings or on any API.
//! - Every deposit and withdrawal is tried on the network first (eth_call, which changes nothing),
//!   with the allowance it will have. Venus reports failures as an error code rather than reverting,
//!   so its result is checked too.
//! - BNB: Venus takes it as it is (vBNB); Aave and Lista take WBNB, so a deposit wraps it first and a
//!   withdrawal unwraps it after.
//! - Rates: Aave's from its pool, Venus's and Lista's from their APIs (for showing only). Balances
//!   come from the network. Anything that couldn't be read is null, never zero.
//!
//! Earn on Base and Ethereum (Morpho vaults) ended when Orvyn moved to BNB Chain only: anything left
//! there is withdrawn with the same wallet at app.morpho.org.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use alloy::network::TransactionBuilder;
use alloy::primitives::{keccak256, Address, B256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::state::{AccountOverride, StateOverride};
use alloy::rpc::types::TransactionRequest;
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use serde_json::{json, Value};

use crate::billing::Call;
use crate::db::db;
use crate::error::{Error, Result};
use crate::evm::{self, BSC};

const USDT: &str = "0x55d398326f99059fF775485246999027B3197955";
const USDC: &str = "0x8AC76a51cc950d9822D68b83fE1Ad97B32Cd580d";
const WBNB: &str = "0xbb4CdB9CBd36B01bD1cBaEBF2De08d9173bc095c";
/// Aave v3's pool on BNB Chain (from its PoolAddressesProvider 0xff75B6da14FfbbfD355Daf7a2731456b3562Ba6D).
const AAVE_POOL: &str = "0x6807dc923806fE8Fd134338EABCA509979a7e0cB";

/// What a market lends. People see BNB; Aave and Lista hold it as WBNB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asset {
    Usdt,
    Usdc,
    Bnb,
}

impl Asset {
    pub fn symbol(self) -> &'static str {
        match self {
            Asset::Usdt => "USDT",
            Asset::Usdc => "USDC",
            Asset::Bnb => "BNB",
        }
    }
    /// The token a market takes (WBNB for BNB; Venus's vBNB takes BNB itself).
    fn token(self) -> &'static str {
        match self {
            Asset::Usdt => USDT,
            Asset::Usdc => USDC,
            Asset::Bnb => WBNB,
        }
    }
    /// Where the token keeps balances and allowances (checked on chain): USDT and USDC at 1 and 2,
    /// WBNB at 3 and 4.
    fn slots(self) -> (u64, u64) {
        match self {
            Asset::Usdt | Asset::Usdc => (1, 2),
            Asset::Bnb => (3, 4),
        }
    }
    /// The smallest deposit: 1 dollar, or 0.002 BNB.
    fn min_deposit(self) -> U256 {
        match self {
            Asset::Bnb => U256::from(2_000_000_000_000_000u64),
            _ => U256::from(1_000_000_000_000_000_000u64),
        }
    }
    fn stable(self) -> bool {
        self != Asset::Bnb
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Aave,
    Venus,
    Lista,
}

impl Protocol {
    pub fn key(self) -> &'static str {
        match self {
            Protocol::Aave => "aave",
            Protocol::Venus => "venus",
            Protocol::Lista => "lista",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Protocol::Aave => "Aave",
            Protocol::Venus => "Venus",
            Protocol::Lista => "Lista",
        }
    }
    fn site(self) -> &'static str {
        match self {
            Protocol::Aave => "https://app.aave.com/?marketName=proto_bnb_v3",
            Protocol::Venus => "https://app.venus.io",
            Protocol::Lista => "https://lista.org/lending",
        }
    }
}

pub struct Market {
    pub id: &'static str,
    pub protocol: Protocol,
    pub asset: Asset,
    pub name: &'static str,
    /// Who runs it: the protocol, or a Lista vault's curator.
    pub by: &'static str,
    /// What holds the person's position: Aave's aToken, Venus's vToken, or Lista's vault.
    pub address: &'static str,
}

/// Checked on chain on 2026-12-08: Aave's aTokens from its pool's reserve data (aBnbUSDT, aBnbUSDC,
/// aBnbWBNB), Venus's markets from its core pool's comptroller (0xfD36…8384), and Lista's vaults
/// (ERC-4626 on Lista's Moolah, 0x8F73…5D8C) by their asset() and name().
pub const MARKETS: &[Market] = &[
    Market { id: "aave-usdt", protocol: Protocol::Aave, asset: Asset::Usdt, name: "Aave USDT", by: "Aave", address: "0xa9251ca9DE909CB71783723713B21E4233fbf1B1" },
    Market { id: "aave-usdc", protocol: Protocol::Aave, asset: Asset::Usdc, name: "Aave USDC", by: "Aave", address: "0x00901a076785e0906d1028c7d6372d247bec7d61" },
    Market { id: "aave-bnb", protocol: Protocol::Aave, asset: Asset::Bnb, name: "Aave BNB", by: "Aave", address: "0x9B00a09492a626678E5A3009982191586C444Df9" },
    Market { id: "venus-usdt", protocol: Protocol::Venus, asset: Asset::Usdt, name: "Venus USDT", by: "Venus", address: "0xfD5840Cd36d94D7229439859C0112a4185BC0255" },
    Market { id: "venus-usdc", protocol: Protocol::Venus, asset: Asset::Usdc, name: "Venus USDC", by: "Venus", address: "0xecA88125a5ADbe82614ffC12D0DB554E2e2867C8" },
    Market { id: "venus-bnb", protocol: Protocol::Venus, asset: Asset::Bnb, name: "Venus BNB", by: "Venus", address: "0xA07c5b74C9B40447a954e1466938b865b6BBea36" },
    Market { id: "lista-usdt", protocol: Protocol::Lista, asset: Asset::Usdt, name: "Gauntlet USDT Vault", by: "Gauntlet on Lista", address: "0x6d6783C146F2B0B2774C1725297f1845dc502525" },
    Market { id: "lista-usdc", protocol: Protocol::Lista, asset: Asset::Usdc, name: "Lista USDC Vault", by: "Lista", address: "0x8a06ac91265dbebe6d4606f45b10993e9a571869" },
    Market { id: "lista-bnb", protocol: Protocol::Lista, asset: Asset::Bnb, name: "Gauntlet x Lista BNB Vault", by: "Gauntlet on Lista", address: "0x57134a64B7cD9F9eb72F8255A671F5Bf2fe3E2d0" },
];

/// Raise this when the risks people accept change: everyone is asked again before their next deposit.
/// 3: Aave, Venus and Lista on BNB Chain.
pub const TERMS_VERSION: i32 = 3;

/// Amounts people type have at most 6 decimal places.
const TYPED_DECIMALS: u8 = 6;
/// BNB left in the wallet after a BNB deposit, for its network fees and a withdrawal's.
const FEE_RESERVE: u64 = 1_000_000_000_000_000; // 0.001 BNB

sol! {
    #[sol(rpc)]
    interface IAavePool {
        function supply(address asset, uint256 amount, address onBehalfOf, uint16 referralCode);
        function withdraw(address asset, uint256 amount, address to) returns (uint256);
        function getReserveData(address asset) view returns (uint256 configuration, uint128 liquidityIndex, uint128 currentLiquidityRate, uint128 variableBorrowIndex, uint128 currentVariableBorrowRate, uint128 currentStableBorrowRate, uint40 lastUpdateTimestamp, uint16 id, address aTokenAddress, address stableDebtTokenAddress, address variableDebtTokenAddress, address interestRateStrategyAddress, uint128 accruedToTreasury, uint128 unbacked, uint128 isolationModeTotalDebt);
    }
    #[sol(rpc)]
    interface IVToken {
        function mint(uint256 mintAmount) returns (uint256);
        function redeem(uint256 redeemTokens) returns (uint256);
        function redeemUnderlying(uint256 redeemAmount) returns (uint256);
        function balanceOf(address owner) view returns (uint256);
        function totalSupply() view returns (uint256);
        function exchangeRateStored() view returns (uint256);
        function getCash() view returns (uint256);
    }
    interface IVBnb {
        function mint() payable;
    }
    #[sol(rpc)]
    interface IVault4626 {
        function deposit(uint256 assets, address receiver) returns (uint256);
        function withdraw(uint256 assets, address receiver, address owner) returns (uint256);
        function redeem(uint256 shares, address receiver, address owner) returns (uint256);
        function balanceOf(address account) view returns (uint256);
        function previewRedeem(uint256 shares) view returns (uint256);
        function totalAssets() view returns (uint256);
        function fee() view returns (uint96);
    }
    #[sol(rpc)]
    interface IToken {
        function totalSupply() view returns (uint256);
    }
    interface IWBNB {
        function deposit() payable;
        function withdraw(uint256 wad);
    }
}

pub fn market(id: &str) -> Result<&'static Market> {
    MARKETS.iter().find(|m| m.id == id).ok_or_else(|| Error::not_found("Orvyn Earn doesn't have that market."))
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Whether Orvyn takes deposits for this market: yes, unless it's in ORVYN_EARN_CLOSED.
pub fn open(m: &Market) -> bool {
    !var("ORVYN_EARN_CLOSED").is_some_and(|ids| ids.split(',').any(|id| id.trim() == m.id || id.trim() == "all"))
}

/// The most Orvyn lets a person have in Earn, in dollars. A value that isn't a whole number means none.
pub fn limit_usd() -> u64 {
    var("ORVYN_EARN_LIMIT_USD").map_or(1000, |v| v.trim().parse().unwrap_or(0))
}

/// Every asset here has 18 decimals on BNB Chain.
fn units(raw: U256) -> f64 {
    evm::from_units(raw, 18)
}

async fn bnb_usd() -> Option<f64> {
    tokio::time::timeout(Duration::from_secs(8), crate::binance::market_price("BNBUSDT")).await.ok().flatten().filter(|p| *p > 0.0)
}

fn dollars(asset: Asset, raw: U256, bnb: Option<f64>) -> Option<f64> {
    if asset.stable() { Some(units(raw)) } else { bnb.map(|p| units(raw) * p) }
}

fn hex0x(data: Vec<u8>) -> String {
    format!("0x{}", hex::encode(data))
}

fn amount(text: &str) -> Result<U256> {
    let typed = crate::wallet_policy::grants::to_units(text.trim(), TYPED_DECIMALS).map_err(|_| Error::invalid("Enter an amount like 12.5, with at most 6 decimal places."))?;
    if typed.is_zero() {
        return Err(Error::invalid("The amount must be more than zero."));
    }
    Ok(typed * U256::from(10u64).pow(U256::from(18 - TYPED_DECIMALS)))
}

async fn soon<T, E>(f: impl std::future::IntoFuture<Output = std::result::Result<T, E>>) -> Option<T> {
    tokio::time::timeout(Duration::from_secs(10), f.into_future()).await.ok()?.ok()
}

fn addr(a: &str) -> Address {
    a.parse().expect("address in MARKETS")
}

// ---------- On the network ----------

#[derive(Debug, Clone, Copy, PartialEq)]
enum Outcome {
    Works,
    /// The contract turned it down.
    Refused,
    /// The network couldn't say.
    Unknown,
}

/// What would happen if `from` made this call now (sending `value` BNB). Changes nothing. Venus says
/// no with an error code instead of reverting: `coded` reads the call's answer as that code.
async fn attempt(from: Address, to: Address, data: Vec<u8>, value: U256, overrides: Option<StateOverride>, coded: bool) -> Outcome {
    let Ok(provider) = evm::provider(BSC.key) else { return Outcome::Unknown };
    let tx = TransactionRequest::default().with_from(from).with_to(to).with_input(data).with_value(value);
    let call = async {
        match overrides {
            Some(o) => provider.call(tx).latest().overrides(o).await,
            None => provider.call(tx).latest().await,
        }
    };
    match tokio::time::timeout(Duration::from_secs(10), call).await {
        Ok(Ok(out)) if coded => {
            if out.len() >= 32 && U256::from_be_slice(&out[..32]).is_zero() { Outcome::Works } else { Outcome::Refused }
        }
        Ok(Ok(_)) => Outcome::Works,
        Ok(Err(e)) => match e.as_error_resp() {
            Some(r) if r.code == 3 || r.message.to_lowercase().contains("revert") => Outcome::Refused,
            _ => Outcome::Unknown,
        },
        Err(_) => Outcome::Unknown,
    }
}

/// The token as it would be once `owner` had let `spender` take `amount` (and, for BNB still to be
/// wrapped, once `owner` held that much WBNB).
fn with_allowance(asset: Asset, owner: Address, spender: Address, amount: U256, holding: bool) -> StateOverride {
    let (balances, allowances) = asset.slots();
    let inner = keccak256((owner, U256::from(allowances)).abi_encode());
    let slot = keccak256((spender, inner).abi_encode());
    let mut diff = vec![(slot, B256::from(amount))];
    if holding {
        diff.push((keccak256((owner, U256::from(balances)).abi_encode()), B256::from(amount)));
    }
    StateOverride::from_iter([(addr(asset.token()), AccountOverride::default().with_state_diff(diff))])
}

/// What someone has in a market, in its asset (Venus: also their vTokens, for "everything").
/// None if it couldn't be read.
async fn held(m: &Market, who: Address) -> Option<(U256, U256)> {
    let provider = evm::provider(BSC.key).ok()?;
    match m.protocol {
        // aTokens are the asset, interest included
        Protocol::Aave => {
            let raw = soon(evm::IERC20::new(addr(m.address), &provider).balanceOf(who).call()).await?;
            Some((raw, raw))
        }
        Protocol::Venus => {
            let c = IVToken::new(addr(m.address), &provider);
            let v = soon(c.balanceOf(who).call()).await?;
            if v.is_zero() {
                return Some((U256::ZERO, U256::ZERO));
            }
            let rate = soon(c.exchangeRateStored().call()).await?;
            Some((v, v * rate / U256::from(10u64).pow(U256::from(18u8))))
        }
        Protocol::Lista => {
            let c = IVault4626::new(addr(m.address), &provider);
            let shares = soon(c.balanceOf(who).call()).await?;
            if shares.is_zero() {
                return Some((U256::ZERO, U256::ZERO));
            }
            Some((shares, soon(c.previewRedeem(shares).call()).await?))
        }
    }
}

// ---------- Rates and sizes, for showing ----------

async fn get_json(url: &str) -> Option<Value> {
    let req = crate::http::client().get(url).timeout(Duration::from_secs(15));
    req.send().await.ok()?.error_for_status().ok()?.json().await.ok()
}

/// Venus's supply rates by vToken, and Lista's by vault (yearly, as fractions). Kept 5 minutes.
async fn api_rates() -> HashMap<String, f64> {
    static KEPT: LazyLock<Mutex<Option<(Instant, HashMap<String, f64>)>>> = LazyLock::new(Default::default);
    if let Some((until, rates)) = KEPT.lock().unwrap().as_ref() {
        if Instant::now() < *until {
            return rates.clone();
        }
    }
    let venus = var("VENUS_API_URL").unwrap_or_else(|| "https://api.venus.io".into());
    let lista = var("LISTA_API_URL").unwrap_or_else(|| "https://api.lista.org".into());
    let (venus_url, lista_url) = (format!("{venus}/markets/core-pool?chainId=56&limit=200"), format!("{lista}/api/moolah/vault/list?page=1&pageSize=100"));
    let (v, l) = tokio::join!(get_json(&venus_url), get_json(&lista_url));
    let mut rates = HashMap::new();
    for m in v.as_ref().and_then(|v| v["result"].as_array()).into_iter().flatten() {
        if let (Some(a), Some(r)) = (m["address"].as_str(), m["supplyApyDecimal"].as_str().and_then(|s| s.parse().ok()).or_else(|| m["supplyApyDecimal"].as_f64())) {
            rates.insert(a.to_lowercase(), r);
        }
    }
    for m in l.as_ref().and_then(|l| l["data"]["list"].as_array()).into_iter().flatten() {
        if let (Some(a), Some(r)) = (m["address"].as_str(), m["apy"].as_str().and_then(|s| s.parse().ok())) {
            rates.insert(a.to_lowercase(), r);
        }
    }
    let complete = MARKETS.iter().filter(|m| m.protocol != Protocol::Aave).all(|m| rates.contains_key(&m.address.to_lowercase()));
    *KEPT.lock().unwrap() = Some((Instant::now() + Duration::from_secs(if complete { 300 } else { 30 }), rates.clone()));
    rates
}

/// A market's yearly rate (after its own fees), how much is in it, and how much it could pay out now.
async fn facts(m: &Market, rates: &HashMap<String, f64>) -> Value {
    let Ok(provider) = evm::provider(BSC.key) else { return json!({}) };
    let (rate, total, cash, fee) = match m.protocol {
        Protocol::Aave => {
            let (pool, a_token, token) = (IAavePool::new(addr(AAVE_POOL), &provider), IToken::new(addr(m.address), &provider), evm::IERC20::new(addr(m.asset.token()), &provider));
            let (reserve, supply, cash) = (pool.getReserveData(addr(m.asset.token())), a_token.totalSupply(), token.balanceOf(addr(m.address)));
            let (reserve, supply, cash) = tokio::join!(soon(reserve.call()), soon(supply.call()), soon(cash.call()));
            // a yearly rate in ray (1e27), compounded each second
            let apy = reserve.map(|r| {
                let apr = evm::from_units(U256::from(r.currentLiquidityRate), 27);
                (1.0 + apr / 31_536_000.0).powf(31_536_000.0) - 1.0
            });
            (apy, supply.map(units), cash.map(units), Some(0.0))
        }
        Protocol::Venus => {
            let c = IVToken::new(addr(m.address), &provider);
            let (supply, rate, cash) = (c.totalSupply(), c.exchangeRateStored(), c.getCash());
            let (supply, rate, cash) = tokio::join!(soon(supply.call()), soon(rate.call()), soon(cash.call()));
            let total = supply.zip(rate).map(|(s, r)| units(s * r / U256::from(10u64).pow(U256::from(18u8))));
            (rates.get(&m.address.to_lowercase()).copied(), total, cash.map(units), Some(0.0))
        }
        Protocol::Lista => {
            let c = IVault4626::new(addr(m.address), &provider);
            let (total, fee) = (c.totalAssets(), c.fee());
            let (total, fee) = tokio::join!(soon(total.call()), soon(fee.call()));
            (rates.get(&m.address.to_lowercase()).copied(), total.map(units), None, fee.map(|f| evm::from_units(U256::from(f), 18)))
        }
    };
    json!({ "rate": rate, "total": total, "cash": cash, "fee": fee })
}

// ---------- What people see and do ----------

async fn accepted(account: &str) -> Result<bool> {
    let version: Option<i32> = sqlx::query_scalar("select version from earn_terms where account_id = $1").bind(account.to_lowercase()).fetch_optional(db()).await?;
    Ok(version.is_some_and(|v| v >= TERMS_VERSION))
}

pub async fn accept_terms(account: &str, version: i64) -> Result<()> {
    if version != i64::from(TERMS_VERSION) {
        return Err(Error::conflict("The risks have been updated. Refresh the page and read them again."));
    }
    sqlx::query("insert into earn_terms (account_id, version) values ($1, $2) on conflict (account_id) do update set version = excluded.version, accepted_at = now() where earn_terms.version < excluded.version")
        .bind(account.to_lowercase())
        .bind(TERMS_VERSION)
        .execute(db())
        .await?;
    Ok(())
}

/// The markets, and what the signed-in person has in them and in their wallet.
pub async fn overview(account: Option<&str>) -> Result<Value> {
    let who = account.map(evm::parse_address).transpose()?;
    let rates = api_rates().await;
    let (markets, bnb, wallet) = tokio::join!(
        futures_util::future::join_all(MARKETS.iter().map(|m| {
            let rates = &rates;
            async move {
                let mine = async {
                    let who = who?;
                    Some(match held(m, who).await {
                        None => Value::Null,
                        Some((_, assets)) => json!({ "amount": units(assets) }),
                    })
                };
                let (mut value, mine) = tokio::join!(facts(m, rates), mine);
                value["id"] = json!(m.id);
                value["protocol"] = json!(m.protocol.key());
                value["protocolName"] = json!(m.protocol.name());
                value["site"] = json!(m.protocol.site());
                value["asset"] = json!(m.asset.symbol());
                value["name"] = json!(m.name);
                value["by"] = json!(m.by);
                value["address"] = json!(m.address);
                value["open"] = json!(open(m));
                value["position"] = mine.unwrap_or(Value::Null);
                value
            }
        })),
        bnb_usd(),
        async {
            let a = account?;
            let (usdt, usdc, bnb, wbnb) = tokio::join!(
                soon(evm::token_balance(BSC.key, USDT, a)),
                soon(evm::token_balance(BSC.key, USDC, a)),
                soon(evm::token_balance(BSC.key, evm::NATIVE, a)),
                soon(evm::token_balance(BSC.key, WBNB, a)),
            );
            Some(json!({ "usdt": usdt.map(units), "usdc": usdc.map(units), "bnb": bnb.map(units), "wbnb": wbnb.map(units), "feeReserve": units(U256::from(FEE_RESERVE)) }))
        },
    );
    let mut markets = markets;
    for m in markets.iter_mut() {
        if let Some(amount) = m["position"]["amount"].as_f64() {
            let usd = if m["asset"] == "BNB" { bnb.map(|p| p * amount) } else { Some(amount) };
            m["position"]["value"] = json!(usd);
        }
    }
    let total: Option<f64> = markets.iter().map(|m| if m["position"].is_null() { None } else { m["position"]["value"].as_f64() }).sum();
    Ok(json!({
        "chainId": BSC.chain_id, "chain": BSC.label, "explorer": BSC.explorer,
        "limitUsd": limit_usd(),
        "bnbUsd": bnb,
        "terms": TERMS_VERSION,
        "accepted": match account { Some(a) => accepted(a).await?, None => false },
        "wallet": wallet,
        "total": account.and(total),
        "markets": markets,
    }))
}

fn calls(list: Vec<Call>) -> Value {
    json!({ "chainId": BSC.chain_id, "chain": BSC.label, "calls": list })
}

/// The calls that put money into a market, each tried first: wrap BNB where the market takes WBNB,
/// let the market take exactly this much, and deposit it.
pub async fn deposit(account: &str, id: &str, text: &str) -> Result<Value> {
    let m = market(id)?;
    if !open(m) {
        return Err(Error::unavailable(format!("{} isn't open for deposits. Withdrawals are always open.", m.name)));
    }
    if !accepted(account).await? {
        return Err(Error::precondition("Read and accept the risks first."));
    }
    let (asset, symbol) = (m.asset, m.asset.symbol());
    let raw = amount(text)?;
    if raw < asset.min_deposit() {
        return Err(Error::invalid(format!("The smallest deposit is {} {symbol}.", units(asset.min_deposit()))));
    }
    let who = evm::parse_address(account)?;
    let unread = || Error::unavailable("Couldn't reach BNB Chain to check this deposit. Nothing was sent. Try again in a moment.");
    let native_market = m.protocol == Protocol::Venus && asset == Asset::Bnb;
    let positions = futures_util::future::join_all(MARKETS.iter().map(|x| held(x, who)));
    let (positions, token_balance, bnb, price) = tokio::join!(
        positions,
        soon(evm::token_balance(BSC.key, asset.token(), account)),
        soon(evm::token_balance(BSC.key, evm::NATIVE, account)),
        bnb_usd(),
    );
    let (token_balance, bnb) = (token_balance.ok_or_else(unread)?, bnb.ok_or_else(unread)?);
    if bnb.is_zero() {
        return Err(Error::invalid("You need a little BNB on BNB Chain to pay the network fee."));
    }
    // BNB: Venus takes it as it is; Aave and Lista take WBNB, using any WBNB you have first
    let wrap = if asset == Asset::Bnb && !native_market { raw.saturating_sub(token_balance) } else { U256::ZERO };
    let needs_bnb = if native_market { raw } else { wrap };
    if asset.stable() && token_balance < raw {
        return Err(Error::invalid(format!("You don't have that much {symbol} on BNB Chain.")));
    }
    if asset == Asset::Bnb && bnb < needs_bnb.saturating_add(U256::from(FEE_RESERVE)) {
        let usable = bnb.saturating_sub(U256::from(FEE_RESERVE)) + if native_market { U256::ZERO } else { token_balance };
        return Err(Error::invalid(format!("You can put in up to {:.4} BNB, keeping about 0.001 BNB for network fees.", (units(usable) * 10_000.0).floor() / 10_000.0)));
    }
    // the limit is in dollars, across every market, with what each has earned
    let holds_bnb = MARKETS.iter().zip(&positions).any(|(x, p)| x.asset == Asset::Bnb && p.is_some_and(|p| !p.1.is_zero()));
    if (asset == Asset::Bnb || holds_bnb) && price.is_none() {
        return Err(Error::unavailable("Couldn't get BNB's price to check your Earn limit. Nothing was sent. Try again in a moment."));
    }
    let mut total = dollars(asset, raw, price).unwrap_or(0.0);
    for (x, p) in MARKETS.iter().zip(positions) {
        total += dollars(x.asset, p.ok_or_else(unread)?.1, price).unwrap_or(0.0);
    }
    if total > limit_usd() as f64 {
        return Err(Error::invalid(format!("For now, you can have up to ${} in Earn in total, including what it has earned.", limit_usd())));
    }

    // what does the depositing, and the call it makes
    let (spender, to, data, value, coded) = match m.protocol {
        Protocol::Aave => {
            let pool = addr(AAVE_POOL);
            (pool, pool, IAavePool::supplyCall { asset: addr(asset.token()), amount: raw, onBehalfOf: who, referralCode: 0 }.abi_encode(), U256::ZERO, false)
        }
        Protocol::Venus if native_market => (Address::ZERO, addr(m.address), IVBnb::mintCall {}.abi_encode(), raw, false),
        Protocol::Venus => (addr(m.address), addr(m.address), IVToken::mintCall { mintAmount: raw }.abi_encode(), U256::ZERO, true),
        Protocol::Lista => (addr(m.address), addr(m.address), IVault4626::depositCall { assets: raw, receiver: who }.abi_encode(), U256::ZERO, false),
    };
    let overrides = (!native_market).then(|| with_allowance(asset, who, spender, raw, !wrap.is_zero()));
    match attempt(who, to, data.clone(), value, overrides, coded).await {
        Outcome::Works => {}
        Outcome::Refused => return Err(Error::conflict(format!("{} can't take this deposit right now. Nothing was sent. Try less, or try again later.", m.name))),
        Outcome::Unknown => return Err(unread()),
    }
    let mut list = vec![];
    if !wrap.is_zero() {
        list.push(Call { to: WBNB.into(), data: hex0x(IWBNB::depositCall {}.abi_encode()), value: wrap.to_string() });
    }
    if !native_market {
        list.push(Call { to: asset.token().into(), data: hex0x(evm::IERC20::approveCall { spender, amount: raw }.abi_encode()), value: "0".into() });
    }
    list.push(Call { to: format!("{to:#x}"), data: hex0x(data), value: value.to_string() });
    let mut out = calls(list);
    out["amount"] = json!(units(raw));
    out["asset"] = json!(symbol);
    out["wrap"] = json!(units(wrap));
    out["amountUsd"] = json!(dollars(asset, raw, price));
    Ok(out)
}

/// The calls that take money out of a market, to the same wallet: an amount, or everything (None).
/// Where the market pays WBNB, a second call turns it back into BNB.
pub async fn withdraw(account: &str, id: &str, text: Option<&str>) -> Result<Value> {
    let m = market(id)?;
    let (asset, symbol) = (m.asset, m.asset.symbol());
    let who = evm::parse_address(account)?;
    let unread = || Error::unavailable("Couldn't reach BNB Chain to read your balance. Your money is still there. Try again in a moment.");
    let (own, assets) = held(m, who).await.ok_or_else(unread)?;
    if assets.is_zero() {
        return Err(Error::invalid(format!("You don't have anything in {}.", m.name)));
    }
    let asked = match text {
        None => assets,
        Some(t) => amount(t)?,
    };
    if asked > assets {
        return Err(Error::invalid(format!("You have {} {symbol} in {}. To take all of it, choose Everything.", shown(assets), m.name)));
    }
    let everything = text.is_none();
    let (to, data, coded) = match m.protocol {
        Protocol::Aave => (addr(AAVE_POOL), IAavePool::withdrawCall { asset: addr(asset.token()), amount: if everything { U256::MAX } else { asked }, to: who }.abi_encode(), false),
        Protocol::Venus if everything => (addr(m.address), IVToken::redeemCall { redeemTokens: own }.abi_encode(), true),
        Protocol::Venus => (addr(m.address), IVToken::redeemUnderlyingCall { redeemAmount: asked }.abi_encode(), true),
        Protocol::Lista if everything => (addr(m.address), IVault4626::redeemCall { shares: own, receiver: who, owner: who }.abi_encode(), false),
        Protocol::Lista => (addr(m.address), IVault4626::withdrawCall { assets: asked, receiver: who, owner: who }.abi_encode(), false),
    };
    // if the network can't say, the wallet still gets the call: it checks for itself before signing
    if attempt(who, to, data.clone(), U256::ZERO, None, coded).await == Outcome::Refused {
        return Err(Error::conflict(format!(
            "{} can't pay out that much right now, because most of what's in it is lent out. Your money is still there. Try a smaller amount, or again later.",
            m.name
        )));
    }
    let mut list = vec![Call { to: format!("{to:#x}"), data: hex0x(data), value: "0".into() }];
    // Aave and Lista pay out WBNB: unwrap what was asked (everything: as read now, so a sliver of
    // interest earned since may stay as WBNB in the wallet)
    if asset == Asset::Bnb && m.protocol != Protocol::Venus {
        list.push(Call { to: WBNB.into(), data: hex0x(IWBNB::withdrawCall { wad: asked }.abi_encode()), value: "0".into() });
    }
    let mut out = calls(list);
    out["amount"] = json!(units(asked));
    out["asset"] = json!(symbol);
    Ok(out)
}

/// An amount rounded down for a message: 2 decimal places for dollars, 5 for BNB.
fn shown(raw: U256) -> String {
    let n = units(raw);
    if n >= 100.0 { format!("{:.2}", (n * 100.0).floor() / 100.0) } else { format!("{:.5}", (n * 100_000.0).floor() / 100_000.0) }
}
