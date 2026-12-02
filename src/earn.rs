//! Orvyn Earn: people lend USDC on Base and Ethereum through Morpho vaults (Vault V2, an ERC-4626 vault run by a
//! curator), from their own wallet. Orvyn never holds the money, charges no fee and has no contract
//! of its own here: it builds the calls, the person's wallet signs them, and both the vault's shares
//! and withdrawn money can only go to that same wallet.
//!
//! - Only the vaults in `VAULTS`. A deposit also needs the vault to be open (ORVYN_EARN_DEPOSITS),
//!   the person to have accepted the risks, and their total to stay within ORVYN_EARN_LIMIT_USD.
//!   Orvyn's limit can't stop someone using the vault directly.
//! - Withdrawals are never closed. They don't depend on those settings or on Morpho's API, and a
//!   vault that's dropped from Earn has to stay in `VAULTS` so people can still withdraw here.
//! - Every deposit and withdrawal is tried on the network first (eth_call, which changes nothing).
//!   That covers the vault's caps, gates and cash. Its own maxDeposit and maxWithdraw always say 0.
//! - No minimum-shares check is needed: a vault's share price can't rise faster than its `maxRate`
//!   (at most 200% a year, about 0.02% an hour), whatever anyone sends it. It can fall, if the vault
//!   takes a loss, and then a deposit gets more shares.
//! - Rates, sizes and what a vault lends against come from Morpho's API and are only for showing.
//!   Balances come from the network. Anything that couldn't be read is null, never zero.
//!
//! Env: ORVYN_EARN_DEPOSITS (the ids of the vaults open for deposits, separated by commas; none by
//! default), ORVYN_EARN_LIMIT_USD (the most Orvyn lets a person have in Earn, 1000 by default),
//! MORPHO_API_URL.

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
use crate::evm::{self, EvmChain, BASE, ETHEREUM};

/// What a vault lends. People see WETH as ETH: deposits wrap their ETH first, withdrawals unwrap it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asset {
    Usdc,
    Weth,
}

impl Asset {
    /// What people see.
    pub fn symbol(self) -> &'static str {
        match self {
            Asset::Usdc => "USDC",
            Asset::Weth => "ETH",
        }
    }
    pub fn decimals(self) -> u8 {
        match self {
            Asset::Usdc => 6,
            Asset::Weth => 18,
        }
    }
    /// The token the vault takes, on that chain.
    pub fn address(self, chain: &EvmChain) -> &'static str {
        match self {
            Asset::Usdc => chain.usdc,
            Asset::Weth => chain.wrapped,
        }
    }
    /// Where the token keeps balances and allowances (mappings), the same on Base and Ethereum:
    /// USDC at 9 and 10, WETH (WETH9) at 3 and 4.
    fn slots(self) -> (u64, u64) {
        match self {
            Asset::Usdc => (9, 10),
            Asset::Weth => (3, 4),
        }
    }
    /// The smallest deposit: 1 USDC, or 0.001 ETH.
    fn min_deposit(self) -> U256 {
        match self {
            Asset::Usdc => U256::from(1_000_000u64),
            Asset::Weth => U256::from(1_000_000_000_000_000u64),
        }
    }
    /// The step withdrawals are worked out in: a cent, or 0.00001 ETH.
    fn step(self) -> U256 {
        match self {
            Asset::Usdc => U256::from(10_000u64),
            Asset::Weth => U256::from(10_000_000_000_000u64),
        }
    }
}

pub struct Vault {
    pub id: &'static str,
    /// Where it is. Every call about it goes to this chain.
    pub chain: &'static EvmChain,
    pub asset: Asset,
    pub name: &'static str,
    /// Who decides what it lends against.
    pub curator: &'static str,
    pub address: &'static str,
}

/// Checked on 2026-12-01: made by Morpho's Vault V2 factory on Base, in USDC, over a year old, and
/// with the controls that could stop people withdrawing or moving their shares (the receive-shares,
/// send-shares and receive-assets gates) given up for good. New markets and adapters need 7 days'
/// notice. Both lend mostly against cbBTC, in the same market, so using both barely spreads the risk.
/// Gauntlet also needs 3 days' notice to change its fees and 7 to add an allocator; Steakhouse
/// needs none for either.
///
/// The Ethereum two, checked on 2026-12-02 from the chain (block 26541847): made by Morpho's Vault V2
/// factory there (0xa1d94f746defa1928926b84fb2596c06926c0405), in USDC, over a year old, the same
/// three gates given up for good and no gate set, 7 days' notice for new markets, adapters and
/// higher caps, and no fees. Gauntlet also needs 3 days' notice to change its fees and 7 to add an
/// allocator; Steakhouse needs none for either (as on Base). Network fees there can be several
/// dollars a transaction.
///
/// The eight added on 2026-12-02, checked from the chain the same day: all made by Morpho's Vault V2
/// factory (Base 0x4501125508079a99ebbebce205dec9593c2b5857, Ethereum as above), in the right asset,
/// the same three gates given up for good and no gate set. Notice for new markets and adapters:
/// 7 days, except Steakhouse High Yield (both) and Gauntlet WETH Balanced (Base): 3 days. Fees:
/// none, except Steakhouse High Yield USDC (both) and Steakhouse Prime ETH (both), which keep 5% of
/// the interest, and Steakhouse can change its fees without notice. "High Yield" and "Frontier"
/// lend against riskier collateral for a higher rate.
pub const VAULTS: &[Vault] = &[
    Vault { id: "gauntlet-usdc-prime", chain: &BASE, asset: Asset::Usdc, name: "Gauntlet USDC Prime", curator: "Gauntlet", address: "0x050ce30b927da55177a4914ec73480238bad56f0" },
    Vault { id: "steakhouse-prime-usdc", chain: &BASE, asset: Asset::Usdc, name: "Steakhouse Prime USDC", curator: "Steakhouse Financial", address: "0xbeef0e0834849acc03f0089f01f4f1eeb06873c9" },
    Vault { id: "steakhouse-prime-usdc-eth", chain: &ETHEREUM, asset: Asset::Usdc, name: "Steakhouse Prime USDC", curator: "Steakhouse Financial", address: "0xbeef088055857739c12cd3765f20b7679def0f51" },
    Vault { id: "gauntlet-usdc-prime-eth", chain: &ETHEREUM, asset: Asset::Usdc, name: "Gauntlet USDC Prime", curator: "Gauntlet", address: "0x8c106eedad96553e64287a5a6839c3cc78afa3d0" },
    Vault { id: "grove-steakhouse-usdc", chain: &BASE, asset: Asset::Usdc, name: "Grove x Steakhouse USDC", curator: "Steakhouse Financial", address: "0xbeef0786756810478b88982de00f3cd7fdb8e7c7" },
    Vault { id: "steakhouse-high-yield-usdc", chain: &BASE, asset: Asset::Usdc, name: "Steakhouse High Yield USDC", curator: "Steakhouse Financial", address: "0xbeeff7ae5e00aae3db302e4b0d8c883810a58100" },
    Vault { id: "gauntlet-usdc-frontier-eth", chain: &ETHEREUM, asset: Asset::Usdc, name: "Gauntlet USDC Frontier", curator: "Gauntlet", address: "0x9a1d6bd5b8642c41f25e0958129b85f8e1176f3e" },
    Vault { id: "steakhouse-high-yield-usdc-eth", chain: &ETHEREUM, asset: Asset::Usdc, name: "Steakhouse High Yield USDC", curator: "Steakhouse Financial", address: "0xbeeff2c5bf38f90e3482a8b19f12e5a6d2fca757" },
    Vault { id: "gauntlet-weth-balanced", chain: &BASE, asset: Asset::Weth, name: "Gauntlet WETH Balanced", curator: "Gauntlet", address: "0xfefec33668e22677c4762d0853d56245a800ff08" },
    Vault { id: "steakhouse-prime-weth", chain: &BASE, asset: Asset::Weth, name: "Steakhouse Prime ETH", curator: "Steakhouse Financial", address: "0xbeef00f0a818894a2cf111644a5098421611100e" },
    Vault { id: "gauntlet-weth-prime-eth", chain: &ETHEREUM, asset: Asset::Weth, name: "Gauntlet WETH Prime", curator: "Gauntlet", address: "0x43fcd85e8d9d003d515f886891b7c742ac9f92da" },
    Vault { id: "steakhouse-prime-weth-eth", chain: &ETHEREUM, asset: Asset::Weth, name: "Steakhouse Prime ETH", curator: "Steakhouse Financial", address: "0xbeef0046fcab1de47e41fb75bb3dc4dfc94108e3" },
];

/// Raise this when the risks people accept change: everyone is asked again before their next deposit.
/// 2: ETH vaults (ETH's price can fall).
pub const TERMS_VERSION: i32 = 2;

const MORPHO_BLUE: &str = "0xbbbbbbbbbb9cc5e90e3b3af64bdaf62c37eeffcb";
/// Amounts people type have at most 6 decimal places, for ETH too.
const TYPED_DECIMALS: u8 = 6;

/// ETH left in the wallet after wrapping, for the network fees of this deposit and a withdrawal.
fn fee_reserve(chain: &EvmChain) -> U256 {
    U256::from(if chain.chain_id == ETHEREUM.chain_id { 3_000_000_000_000_000u64 } else { 200_000_000_000_000u64 })
}

sol! {
    #[sol(rpc)]
    interface IVaultV2 {
        function balanceOf(address account) external view returns (uint256);
        function previewDeposit(uint256 assets) external view returns (uint256);
        function previewRedeem(uint256 shares) external view returns (uint256);
        function performanceFee() external view returns (uint96);
        function managementFee() external view returns (uint96);
        function deposit(uint256 assets, address onBehalf) external returns (uint256);
        function withdraw(uint256 assets, address receiver, address onBehalf) external returns (uint256);
        function redeem(uint256 shares, address receiver, address onBehalf) external returns (uint256);
    }
    interface IWETH {
        function deposit() external payable;
        function withdraw(uint256 wad) external;
    }
    #[sol(rpc)]
    interface IMorpho {
        function idToMarketParams(bytes32 id) external view returns (address loanToken, address collateralToken, address oracle, address irm, uint256 lltv);
    }
}

pub fn vault(id: &str) -> Result<&'static Vault> {
    VAULTS.iter().find(|v| v.id == id).ok_or_else(|| Error::not_found("Orvyn Earn doesn't have that vault."))
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Whether Orvyn takes deposits for this vault.
pub fn open(v: &Vault) -> bool {
    var("ORVYN_EARN_DEPOSITS").is_some_and(|ids| ids.split(',').any(|id| id.trim() == v.id))
}

/// The most Orvyn lets a person have in Earn, in dollars. A value that isn't a whole number means none.
pub fn limit_usd() -> u64 {
    var("ORVYN_EARN_LIMIT_USD").map_or(1000, |v| v.trim().parse().unwrap_or(0))
}

/// An amount of a vault's asset, from its smallest unit.
fn units(asset: Asset, raw: U256) -> f64 {
    evm::from_units(raw, asset.decimals())
}

/// ETH's price in dollars, for the limit and for totals. None if it couldn't be read.
async fn eth_usd() -> Option<f64> {
    tokio::time::timeout(Duration::from_secs(8), crate::binance::market_price("ETHUSDT")).await.ok().flatten().filter(|p| *p > 0.0)
}

/// What an amount of a vault's asset is worth in dollars (USDC: itself).
fn dollars(asset: Asset, raw: U256, eth: Option<f64>) -> Option<f64> {
    match asset {
        Asset::Usdc => Some(units(asset, raw)),
        Asset::Weth => eth.map(|p| units(asset, raw) * p),
    }
}

fn hex0x(data: Vec<u8>) -> String {
    format!("0x{}", hex::encode(data))
}

fn amount(asset: Asset, text: &str) -> Result<U256> {
    let typed = crate::wallet_policy::grants::to_units(text.trim(), TYPED_DECIMALS).map_err(|_| Error::invalid("Enter an amount like 12.5, with at most 6 decimal places."))?;
    if typed.is_zero() {
        return Err(Error::invalid("The amount must be more than zero."));
    }
    Ok(typed * U256::from(10u64).pow(U256::from(asset.decimals() - TYPED_DECIMALS)))
}

async fn soon<T, E>(f: impl std::future::IntoFuture<Output = std::result::Result<T, E>>) -> Option<T> {
    tokio::time::timeout(Duration::from_secs(10), f.into_future()).await.ok()?.ok()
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

/// What would happen if `from` made this call now. Changes nothing.
async fn attempt(chain: &EvmChain, from: Address, to: Address, data: Vec<u8>, overrides: Option<StateOverride>) -> Outcome {
    let Ok(provider) = evm::provider(chain.key) else { return Outcome::Unknown };
    let tx = TransactionRequest::default().with_from(from).with_to(to).with_input(data);
    // On finished blocks: left alone, this asks about "pending", the block still being built.
    let call = async {
        match overrides {
            Some(o) => provider.call(tx).latest().overrides(o).await,
            None => provider.call(tx).latest().await,
        }
    };
    match tokio::time::timeout(Duration::from_secs(10), call).await {
        Ok(Ok(_)) => Outcome::Works,
        Ok(Err(e)) => match e.as_error_resp() {
            Some(r) if r.code == 3 || r.message.to_lowercase().contains("revert") => Outcome::Refused,
            _ => Outcome::Unknown,
        },
        Err(_) => Outcome::Unknown,
    }
}

/// The vault's token as it would be once `owner` had let `spender` take `amount` (and, for ETH still
/// to be wrapped, once `owner` held that much of it).
fn with_allowance(v: &Vault, owner: Address, spender: Address, amount: U256, holding: bool) -> Result<StateOverride> {
    let (balances, allowances) = v.asset.slots();
    let inner = keccak256((owner, U256::from(allowances)).abi_encode());
    let slot = keccak256((spender, inner).abi_encode());
    let mut diff = vec![(slot, B256::from(amount))];
    if holding {
        diff.push((keccak256((owner, U256::from(balances)).abi_encode()), B256::from(amount)));
    }
    let account = AccountOverride::default().with_state_diff(diff);
    Ok(StateOverride::from_iter([(evm::parse_address(v.asset.address(v.chain))?, account)]))
}

/// What someone has in a vault: its shares, and what they're worth. None if it couldn't be read.
async fn held(v: &Vault, account: Address) -> Option<(U256, U256)> {
    let c = IVaultV2::new(v.address.parse().ok()?, evm::provider(v.chain.key).ok()?);
    let shares = soon(c.balanceOf(account).call()).await?;
    if shares.is_zero() {
        return Some((U256::ZERO, U256::ZERO));
    }
    Some((shares, soon(c.previewRedeem(shares).call()).await?))
}

/// The most someone could withdraw right now: all of it, unless the vault is short of cash (to the
/// cent, or 0.00001 ETH, rounded down). None if the network couldn't say.
async fn withdrawable(v: &Vault, account: Address, shares: U256, assets: U256) -> Option<U256> {
    let to: Address = v.address.parse().ok()?;
    if shares.is_zero() {
        return Some(U256::ZERO);
    }
    match attempt(v.chain, account, to, IVaultV2::redeemCall { shares, receiver: account, onBehalf: account }.abi_encode(), None).await {
        Outcome::Works => return Some(assets),
        Outcome::Unknown => return None,
        Outcome::Refused => {}
    }
    let cent = v.asset.step();
    let (mut works, mut too_much) = (U256::ZERO, assets / cent + U256::from(1u8));
    while too_much - works > U256::from(1u8) {
        let cents = (works + too_much) / U256::from(2u8);
        match attempt(v.chain, account, to, IVaultV2::withdrawCall { assets: cents * cent, receiver: account, onBehalf: account }.abi_encode(), None).await {
            Outcome::Works => works = cents,
            Outcome::Refused => too_much = cents,
            Outcome::Unknown => return None,
        }
    }
    Some(works * cent)
}

/// The vault's own fees, as fractions: of the interest, and of the whole deposit a year.
async fn fees(v: &Vault) -> Option<(f64, f64)> {
    let c = IVaultV2::new(v.address.parse().ok()?, evm::provider(v.chain.key).ok()?);
    let (performance, management) = (c.performanceFee(), c.managementFee());
    let (performance, management) = tokio::join!(soon(performance.call()), soon(management.call()));
    Some((evm::from_units(U256::from(performance?), 18), evm::from_units(U256::from(management?), 18) * 31_536_000.0))
}

// ---------- From Morpho's API, for showing ----------

async fn morpho(path: &str) -> Option<Value> {
    let base = var("MORPHO_API_URL").unwrap_or_else(|| "https://api.morpho.org".into());
    let req = crate::http::client().get(format!("{base}{path}")).timeout(Duration::from_secs(8));
    let body: Value = req.send().await.ok()?.error_for_status().ok()?.json().await.ok()?;
    body.get("data").cloned()
}

/// An amount of the vault's asset, which Morpho sends as a string of its smallest unit.
fn raw_units(asset: Asset, v: &Value) -> Option<f64> {
    v.as_str()?.parse::<U256>().ok().map(|raw| units(asset, raw))
}

/// What a Morpho market lends against ("cbBTC"). That never changes, so it's kept.
async fn collateral(chain: &EvmChain, market: &str) -> Option<String> {
    static SYMBOLS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);
    let key = format!("{}:{market}", chain.chain_id);
    if let Some(s) = SYMBOLS.lock().unwrap().get(&key) {
        return Some(s.clone());
    }
    let provider = evm::provider(chain.key).ok()?;
    let token = soon(IMorpho::new(MORPHO_BLUE.parse().ok()?, &provider).idToMarketParams(market.parse().ok()?).call()).await?.collateralToken;
    let symbol = if token.is_zero() { "Not lent".into() } else { crate::http::clip(&soon(evm::IERC20::new(token, &provider).symbol().call()).await?, 24) };
    SYMBOLS.lock().unwrap().insert(key, symbol.clone());
    Some(symbol)
}

/// What a vault lends against, largest first, as fractions of everything in it. Anything that isn't
/// lent through a market we can name is "Other", so the parts always add up.
async fn backing(v: &Vault, allocations: &Value) -> Option<Vec<Value>> {
    let (chain, asset) = (v.chain, v.asset);
    // too little to name: under a dollar, or 0.0005 ETH
    let dust = if asset == Asset::Weth { 0.0005 } else { 1.0 };
    let (mut total, mut named) = (0.0, HashMap::<String, f64>::new());
    for a in allocations["allocations"].as_array()? {
        let caps = a["caps"].as_array()?;
        total += caps.iter().find(|c| c["cap_type"] == "adapter").and_then(|c| raw_units(asset, &c["real_assets"]))?;
        for c in caps.iter().filter(|c| c["cap_type"] == "market_v1") {
            let lent = raw_units(asset, &c["expected_supply_assets"])?;
            if lent >= dust {
                *named.entry(collateral(chain, c["market_id"].as_str()?).await?).or_default() += lent;
            }
        }
    }
    if total <= 0.0 {
        return None;
    }
    let mut parts: Vec<(String, f64)> = named.into_iter().map(|(s, n)| (s, n / total)).collect();
    parts.sort_by(|a, b| b.1.total_cmp(&a.1));
    let rest = 1.0 - parts.iter().take(4).map(|p| p.1).sum::<f64>();
    parts.truncate(4);
    if rest > 0.0005 {
        parts.push(("Other".into(), rest));
    }
    Some(parts.into_iter().map(|(symbol, share)| json!({ "symbol": symbol, "share": share })).collect())
}

/// A vault's rates, size, cash, fees and what it lends against. Kept for 5 minutes (30 seconds if
/// something is missing).
async fn facts(v: &'static Vault) -> Value {
    static KEPT: LazyLock<Mutex<HashMap<&'static str, (Instant, Value)>>> = LazyLock::new(Default::default);
    if let Some((until, value)) = KEPT.lock().unwrap().get(v.id) {
        if Instant::now() < *until {
            return value.clone();
        }
    }
    let k = format!("{}:{}", v.chain.chain_id, v.address);
    let (month, week, state, lending, fee) = (
        format!("/v1/vaults-v2/{k}/apy-averages?lookback=thirty_days"),
        format!("/v1/vaults-v2/{k}/apy-averages?lookback=seven_days"),
        format!("/v1/vaults-v2/{k}/state"),
        format!("/v0/vaults-v2/{k}/allocations"),
        fees(v),
    );
    let (month, week, state, lending, fee) = tokio::join!(morpho(&month), morpho(&week), morpho(&state), morpho(&lending), fee);
    let backing = match &lending {
        Some(a) => backing(v, a).await,
        None => None,
    };
    let rate = |v: &Option<Value>| v.as_ref().and_then(|v| v["apy"].as_f64());
    // in the vault's asset
    let money = |key: &str| state.as_ref().and_then(|s| raw_units(v.asset, &s[key]));
    let value = json!({
        // what it really paid, a year: the change in its share price, so after its fees
        "rate30d": rate(&month), "rate7d": rate(&week),
        "total": money("total_assets"), "cash": money("withdrawable_assets"),
        "performanceFee": fee.map(|f| f.0), "managementFee": fee.map(|f| f.1),
        "backing": backing,
    });
    let complete = value.as_object().is_some_and(|o| o.values().all(|v| !v.is_null()));
    KEPT.lock().unwrap().insert(v.id, (Instant::now() + Duration::from_secs(if complete { 300 } else { 30 }), value.clone()));
    value
}

/// What someone has earned in a vault, as Morpho works it out (after losses). None if it can't say.
async fn earned(v: &Vault, account: Address) -> Option<f64> {
    let p = morpho(&format!("/v0/vaults-v2/{}:{}/users/{account}/position/performance", v.chain.chain_id, v.address)).await?;
    let text = p["net_earnings_assets"].as_str()?;
    let (sign, digits) = text.strip_prefix('-').map_or((1.0, text), |d| (-1.0, d));
    Some(sign * units(v.asset, digits.parse().ok()?))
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

/// The vaults, and what the signed-in person has in them.
pub async fn overview(account: Option<&str>) -> Result<Value> {
    let who = account.map(evm::parse_address).transpose()?;
    let vaults = futures_util::future::join_all(VAULTS.iter().map(|v| async move {
        let mine = async {
            let who = who?;
            Some(match held(v, who).await {
                None => Value::Null,
                Some((shares, _)) if shares.is_zero() => json!({ "amount": 0.0, "value": 0.0, "withdrawable": 0.0, "earned": null }),
                Some((shares, assets)) => {
                    let (out, earned) = tokio::join!(withdrawable(v, who, shares, assets), earned(v, who));
                    // amount, withdrawable and earned: in the vault's asset. value: in dollars (for ETH,
                    // filled in below; null if ETH's price couldn't be read)
                    json!({ "amount": units(v.asset, assets), "value": dollars(v.asset, assets, None), "withdrawable": out.map(|o| units(v.asset, o)), "earned": earned })
                }
            })
        };
        let (mut value, mine) = tokio::join!(facts(v), mine);
        value["asset"] = json!(v.asset.symbol());
        value["id"] = json!(v.id);
        value["name"] = json!(v.name);
        value["curator"] = json!(v.curator);
        value["address"] = json!(v.address);
        value["chainId"] = json!(v.chain.chain_id);
        value["chain"] = json!(v.chain.label);
        value["chainKey"] = json!(v.chain.key);
        value["explorer"] = json!(v.chain.explorer);
        value["open"] = json!(open(v));
        value["position"] = mine.unwrap_or(Value::Null);
        value
    }));
    // USDC, ETH (for network fees and ETH vaults) and WETH on each chain Earn uses.
    let wallet = async {
        let a = account?;
        let mut chains: Vec<&EvmChain> = vec![];
        for v in VAULTS {
            if !chains.iter().any(|c| c.key == v.chain.key) {
                chains.push(v.chain);
            }
        }
        let read = futures_util::future::join_all(chains.iter().map(|c| async move {
            let (usd, eth, weth) = tokio::join!(soon(evm::token_balance(c.key, c.usdc, a)), soon(evm::token_balance(c.key, evm::NATIVE, a)), soon(evm::token_balance(c.key, c.wrapped, a)));
            (c.key, json!({ "usdc": usd.map(|u| units(Asset::Usdc, u)), "eth": eth.map(evm::to_bnb), "weth": weth.map(|w| units(Asset::Weth, w)), "feeReserve": units(Asset::Weth, fee_reserve(c)) }))
        }))
        .await;
        let mut out = serde_json::Map::new();
        for (k, v) in read {
            out.insert(k.to_string(), v);
        }
        // Base's, where it always was, for older apps.
        let base = out.get(BASE.key).cloned().unwrap_or(Value::Null);
        let mut w = base.as_object().cloned().unwrap_or_default();
        w.insert("chains".into(), Value::Object(out));
        Some(Value::Object(w))
    };
    let (mut vaults, wallet) = tokio::join!(vaults, wallet);
    // ETH in a vault is counted in dollars at ETH's price, read only when someone has some
    let holds_eth = |v: &Value| v["asset"] == "ETH" && v["position"]["amount"].as_f64().is_some_and(|x| x > 0.0);
    let eth = if vaults.iter().any(holds_eth) { eth_usd().await } else { None };
    for v in vaults.iter_mut().filter(|v| holds_eth(v)) {
        v["position"]["value"] = json!(eth.map(|p| p * v["position"]["amount"].as_f64().unwrap_or(0.0)));
    }
    // in dollars: null if anything (a balance, or ETH's price) couldn't be read
    let total: Option<f64> = vaults.iter().map(|v| v["position"]["value"].as_f64()).sum();
    Ok(json!({
        // Base, for older apps: each vault now says its own chain.
        "chainId": BASE.chain_id, "chain": BASE.label, "explorer": BASE.explorer,
        "limitUsd": limit_usd(),
        "ethUsd": eth,
        "terms": TERMS_VERSION,
        "accepted": match account { Some(a) => accepted(a).await?, None => false },
        "wallet": wallet,
        "total": account.and(total),
        "vaults": vaults,
    }))
}

fn calls(chain: &EvmChain, calls: Vec<Call>) -> Value {
    json!({ "chainId": chain.chain_id, "chain": chain.label, "calls": calls })
}

/// The calls that put money into a vault: for ETH, wrap what isn't already WETH; then let the vault
/// take exactly this much, and deposit it. Tried first.
pub async fn deposit(account: &str, id: &str, text: &str) -> Result<Value> {
    let v = vault(id)?;
    if !open(v) {
        return Err(Error::unavailable(format!("{} isn't open for deposits. Withdrawals are always open.", v.name)));
    }
    if !accepted(account).await? {
        return Err(Error::precondition("Read and accept the risks first."));
    }
    let (asset, symbol) = (v.asset, v.asset.symbol());
    let raw = amount(asset, text)?;
    if raw < asset.min_deposit() {
        return Err(Error::invalid(format!("The smallest deposit is {} {symbol}.", units(asset, asset.min_deposit()))));
    }
    let (who, to) = (evm::parse_address(account)?, evm::parse_address(v.address)?);
    let c = v.chain;
    let token = asset.address(c);
    let unread = || Error::unavailable(format!("Couldn't reach {} to check this deposit. Nothing was sent. Try again in a moment.", c.label));

    let positions = futures_util::future::join_all(VAULTS.iter().map(|v| held(v, who)));
    let (positions, balance, eth, fee) =
        tokio::join!(positions, soon(evm::token_balance(c.key, token, account)), soon(evm::token_balance(c.key, evm::NATIVE, account)), fees(v));
    let (balance, eth) = (balance.ok_or_else(unread)?, eth.ok_or_else(unread)?);
    // ETH vaults: what's already WETH goes in as it is, and the rest is wrapped from ETH
    let wrap = if asset == Asset::Weth { raw.saturating_sub(balance) } else { U256::ZERO };
    if asset == Asset::Usdc && balance < raw {
        return Err(Error::invalid(format!("You don't have that much USDC on {}.", c.label)));
    }
    if eth.is_zero() {
        return Err(Error::invalid(format!("You need a little ETH on {} to pay the network fee.", c.label)));
    }
    if asset == Asset::Weth && eth < wrap.saturating_add(fee_reserve(c)) {
        let most = balance + eth.saturating_sub(fee_reserve(c));
        return Err(Error::invalid(format!(
            "You can put in up to {:.4} ETH on {}, keeping about {} ETH for network fees.",
            (units(asset, most) * 10_000.0).floor() / 10_000.0,
            c.label,
            units(asset, fee_reserve(c))
        )));
    }
    // The limit is in dollars, counting every vault on every network, and what each has earned.
    let price_needed = asset == Asset::Weth || VAULTS.iter().zip(&positions).any(|(v, p)| v.asset == Asset::Weth && p.is_some_and(|p| !p.0.is_zero()));
    let price = if price_needed { eth_usd().await } else { None };
    if price_needed && price.is_none() {
        return Err(Error::unavailable("Couldn't get ETH's price to check your Earn limit. Nothing was sent. Try again in a moment."));
    }
    let mut total = dollars(asset, raw, price).unwrap_or(0.0);
    for (v, p) in VAULTS.iter().zip(positions) {
        total += dollars(v.asset, p.ok_or_else(unread)?.1, price).unwrap_or(0.0);
    }
    if total > limit_usd() as f64 {
        return Err(Error::invalid(format!("For now, you can have up to ${} in Earn in total, including what it has earned.", limit_usd())));
    }
    let (performance, management) = fee.ok_or_else(unread)?;
    let data = IVaultV2::depositCall { assets: raw, onBehalf: who }.abi_encode();
    match attempt(c, who, to, data.clone(), Some(with_allowance(v, who, to, raw, !wrap.is_zero())?)).await {
        Outcome::Works => {}
        Outcome::Refused => return Err(Error::conflict(format!("{} can't take this deposit right now. Nothing was sent. Try less, or try again later.", v.name))),
        Outcome::Unknown => return Err(unread()),
    }
    let approve = evm::IERC20::approveCall { spender: to, amount: raw }.abi_encode();
    let mut list = vec![];
    if !wrap.is_zero() {
        list.push(Call { to: token.into(), data: hex0x(IWETH::depositCall {}.abi_encode()), value: wrap.to_string() });
    }
    list.push(Call { to: token.into(), data: hex0x(approve), value: "0".into() });
    list.push(Call { to: v.address.into(), data: hex0x(data), value: "0".into() });
    let mut out = calls(c, list);
    // read just now, for the person to check before they sign
    out["amount"] = json!(units(asset, raw));
    out["asset"] = json!(symbol);
    out["wrap"] = json!(units(asset, wrap));
    out["amountUsd"] = json!(dollars(asset, raw, price));
    out["performanceFee"] = json!(performance);
    out["managementFee"] = json!(management);
    Ok(out)
}

/// The call that takes money out of a vault, to the same wallet: an amount, or everything (None).
/// For ETH vaults, a second call turns the WETH back into ETH.
pub async fn withdraw(account: &str, id: &str, text: Option<&str>) -> Result<Value> {
    let v = vault(id)?;
    let (asset, symbol) = (v.asset, v.asset.symbol());
    let (who, to) = (evm::parse_address(account)?, evm::parse_address(v.address)?);
    let unread = || Error::unavailable(format!("Couldn't reach {} to read your balance. Your money is still in the vault. Try again in a moment.", v.chain.label));
    let (data, asked) = match text {
        // by its shares, so nothing is left behind
        None => {
            let (shares, assets) = held(v, who).await.ok_or_else(unread)?;
            if shares.is_zero() {
                return Err(Error::invalid(format!("You don't have anything in {}.", v.name)));
            }
            (IVaultV2::redeemCall { shares, receiver: who, onBehalf: who }.abi_encode(), assets)
        }
        Some(text) => {
            let assets = amount(asset, text)?;
            (IVaultV2::withdrawCall { assets, receiver: who, onBehalf: who }.abi_encode(), assets)
        }
    };
    // If the network can't say, the wallet still gets the call: it checks for itself before signing.
    if attempt(v.chain, who, to, data.clone(), None).await == Outcome::Refused {
        let (shares, assets) = held(v, who).await.ok_or_else(unread)?;
        if asked > assets {
            return Err(Error::invalid(format!("You have {} {symbol} in {}. To take all of it, choose Everything.", shown(asset, assets), v.name)));
        }
        let now = withdrawable(v, who, shares, assets).await.ok_or_else(unread)?;
        return Err(Error::conflict(if now.is_zero() {
            format!("{} has no cash to pay out right now, because it's all lent out. Your money is still in the vault. Try again later.", v.name)
        } else {
            format!("{} can pay out up to {} {symbol} right now, because the rest is lent out. Withdraw that much, then try again later.", v.name, shown(asset, now))
        }));
    }
    let mut list = vec![Call { to: v.address.into(), data: hex0x(data), value: "0".into() }];
    if asset == Asset::Weth {
        // what it pays out, as ETH (everything: at today's share price, which only rises unless the
        // vault takes a loss; then this call fails and the WETH stays in the wallet)
        list.push(Call { to: asset.address(v.chain).into(), data: hex0x(IWETH::withdrawCall { wad: asked }.abi_encode()), value: "0".into() });
    }
    let mut out = calls(v.chain, list);
    out["amount"] = json!(units(asset, asked));
    out["asset"] = json!(symbol);
    Ok(out)
}

/// An amount rounded down for a message: 2 decimal places for USDC, 5 for ETH.
fn shown(asset: Asset, raw: U256) -> String {
    match asset {
        Asset::Usdc => format!("{:.2}", (units(asset, raw) * 100.0).floor() / 100.0),
        Asset::Weth => format!("{:.5}", (units(asset, raw) * 100_000.0).floor() / 100_000.0),
    }
}
