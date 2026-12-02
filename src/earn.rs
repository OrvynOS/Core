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

pub struct Vault {
    pub id: &'static str,
    /// Where it is. Every call about it goes to this chain.
    pub chain: &'static EvmChain,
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
pub const VAULTS: &[Vault] = &[
    Vault { id: "gauntlet-usdc-prime", chain: &BASE, name: "Gauntlet USDC Prime", curator: "Gauntlet", address: "0x050ce30b927da55177a4914ec73480238bad56f0" },
    Vault { id: "steakhouse-prime-usdc", chain: &BASE, name: "Steakhouse Prime USDC", curator: "Steakhouse Financial", address: "0xbeef0e0834849acc03f0089f01f4f1eeb06873c9" },
    Vault { id: "steakhouse-prime-usdc-eth", chain: &ETHEREUM, name: "Steakhouse Prime USDC", curator: "Steakhouse Financial", address: "0xbeef088055857739c12cd3765f20b7679def0f51" },
    Vault { id: "gauntlet-usdc-prime-eth", chain: &ETHEREUM, name: "Gauntlet USDC Prime", curator: "Gauntlet", address: "0x8c106eedad96553e64287a5a6839c3cc78afa3d0" },
];

/// Raise this when the risks people accept change: everyone is asked again before their next deposit.
pub const TERMS_VERSION: i32 = 1;

const MORPHO_BLUE: &str = "0xbbbbbbbbbb9cc5e90e3b3af64bdaf62c37eeffcb";
const DECIMALS: u8 = 6;
/// Where USDC keeps its allowances, on Base and on Ethereum: mapping(owner => mapping(spender =>
/// uint256)) at slot 10.
const USDC_ALLOWANCES: u64 = 10;
const MIN_DEPOSIT: u64 = 1_000_000;
const CENT: u64 = 10_000;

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

/// The most Orvyn lets a person have in Earn, in USDC. A value that isn't a whole number means none.
pub fn limit_usd() -> u64 {
    var("ORVYN_EARN_LIMIT_USD").map_or(1000, |v| v.trim().parse().unwrap_or(0))
}

fn usdc(raw: U256) -> f64 {
    evm::from_units(raw, DECIMALS)
}

fn hex0x(data: Vec<u8>) -> String {
    format!("0x{}", hex::encode(data))
}

fn amount(text: &str) -> Result<U256> {
    let raw = crate::wallet_policy::grants::to_units(text.trim(), DECIMALS).map_err(|_| Error::invalid("Enter an amount like 12.5, with at most 6 decimal places."))?;
    if raw.is_zero() {
        return Err(Error::invalid("The amount must be more than zero."));
    }
    Ok(raw)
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

/// USDC as it would be once `owner` had let `spender` take `amount`.
fn with_allowance(chain: &EvmChain, owner: Address, spender: Address, amount: U256) -> Result<StateOverride> {
    let inner = keccak256((owner, U256::from(USDC_ALLOWANCES)).abi_encode());
    let slot = keccak256((spender, inner).abi_encode());
    let account = AccountOverride::default().with_state_diff([(slot, B256::from(amount))]);
    Ok(StateOverride::from_iter([(evm::parse_address(chain.usdc)?, account)]))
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
/// cent, rounded down). None if the network couldn't say.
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
    let cent = U256::from(CENT);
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

/// An amount of USDC, which Morpho sends as a string of its smallest unit.
fn raw_usdc(v: &Value) -> Option<f64> {
    v.as_str()?.parse::<U256>().ok().map(usdc)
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
async fn backing(chain: &EvmChain, allocations: &Value) -> Option<Vec<Value>> {
    let (mut total, mut named) = (0.0, HashMap::<String, f64>::new());
    for a in allocations["allocations"].as_array()? {
        let caps = a["caps"].as_array()?;
        total += caps.iter().find(|c| c["cap_type"] == "adapter").and_then(|c| raw_usdc(&c["real_assets"]))?;
        for c in caps.iter().filter(|c| c["cap_type"] == "market_v1") {
            let lent = raw_usdc(&c["expected_supply_assets"])?;
            if lent >= 1.0 {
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
        Some(a) => backing(v.chain, a).await,
        None => None,
    };
    let rate = |v: &Option<Value>| v.as_ref().and_then(|v| v["apy"].as_f64());
    let money = |key: &str| state.as_ref().and_then(|s| raw_usdc(&s[key]));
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
    Some(sign * usdc(digits.parse().ok()?))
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
                Some((shares, _)) if shares.is_zero() => json!({ "value": 0.0, "withdrawable": 0.0, "earned": null }),
                Some((shares, assets)) => {
                    let (out, earned) = tokio::join!(withdrawable(v, who, shares, assets), earned(v, who));
                    json!({ "value": usdc(assets), "withdrawable": out.map(usdc), "earned": earned })
                }
            })
        };
        let (mut value, mine) = tokio::join!(facts(v), mine);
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
    // USDC and ETH (for network fees) on each chain Earn uses.
    let wallet = async {
        let a = account?;
        let mut chains: Vec<&EvmChain> = vec![];
        for v in VAULTS {
            if !chains.iter().any(|c| c.key == v.chain.key) {
                chains.push(v.chain);
            }
        }
        let read = futures_util::future::join_all(chains.iter().map(|c| async move {
            let (usd, eth) = tokio::join!(soon(evm::token_balance(c.key, c.usdc, a)), soon(evm::token_balance(c.key, evm::NATIVE, a)));
            (c.key, json!({ "usdc": usd.map(usdc), "eth": eth.map(evm::to_bnb) }))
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
    let (vaults, wallet) = tokio::join!(vaults, wallet);
    let total: Option<f64> = vaults.iter().map(|v| v["position"]["value"].as_f64()).sum();
    Ok(json!({
        // Base, for older apps: each vault now says its own chain.
        "chainId": BASE.chain_id, "chain": BASE.label, "explorer": BASE.explorer,
        "limitUsd": limit_usd(),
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

/// The calls that put USDC into a vault: let it take exactly this much, then deposit it. Tried first.
pub async fn deposit(account: &str, id: &str, text: &str) -> Result<Value> {
    let v = vault(id)?;
    if !open(v) {
        return Err(Error::unavailable(format!("{} isn't open for deposits. Withdrawals are always open.", v.name)));
    }
    if !accepted(account).await? {
        return Err(Error::precondition("Read and accept the risks first."));
    }
    let raw = amount(text)?;
    if raw < U256::from(MIN_DEPOSIT) {
        return Err(Error::invalid("The smallest deposit is 1 USDC."));
    }
    let (who, to) = (evm::parse_address(account)?, evm::parse_address(v.address)?);
    let c = v.chain;
    let unread = || Error::unavailable(format!("Couldn't reach {} to check this deposit. Nothing was sent. Try again in a moment.", c.label));

    let positions = futures_util::future::join_all(VAULTS.iter().map(|v| held(v, who)));
    let (positions, balance, eth, fee) =
        tokio::join!(positions, soon(evm::token_balance(c.key, c.usdc, account)), soon(evm::token_balance(c.key, evm::NATIVE, account)), fees(v));
    if balance.ok_or_else(unread)? < raw {
        return Err(Error::invalid(format!("You don't have that much USDC on {}.", c.label)));
    }
    if eth.ok_or_else(unread)?.is_zero() {
        return Err(Error::invalid(format!("You need a little ETH on {} to pay the network fee.", c.label)));
    }
    let mut total = raw;
    for p in positions {
        total = total.saturating_add(p.ok_or_else(unread)?.1);
    }
    if total > U256::from(limit_usd()).saturating_mul(U256::from(1_000_000u64)) {
        return Err(Error::invalid(format!("For now, you can have up to ${} in Earn in total, including what it has earned.", limit_usd())));
    }
    let (performance, management) = fee.ok_or_else(unread)?;
    let data = IVaultV2::depositCall { assets: raw, onBehalf: who }.abi_encode();
    match attempt(c, who, to, data.clone(), Some(with_allowance(c, who, to, raw)?)).await {
        Outcome::Works => {}
        Outcome::Refused => return Err(Error::conflict(format!("{} can't take this deposit right now. Nothing was sent. Try less, or try again later.", v.name))),
        Outcome::Unknown => return Err(unread()),
    }
    let approve = evm::IERC20::approveCall { spender: to, amount: raw }.abi_encode();
    let mut out = calls(c, vec![
        Call { to: c.usdc.into(), data: hex0x(approve), value: "0".into() },
        Call { to: v.address.into(), data: hex0x(data), value: "0".into() },
    ]);
    // read just now, for the person to check before they sign
    out["amount"] = json!(usdc(raw));
    out["performanceFee"] = json!(performance);
    out["managementFee"] = json!(management);
    Ok(out)
}

/// The call that takes USDC out of a vault, to the same wallet: an amount, or everything (None).
pub async fn withdraw(account: &str, id: &str, text: Option<&str>) -> Result<Value> {
    let v = vault(id)?;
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
            let assets = amount(text)?;
            (IVaultV2::withdrawCall { assets, receiver: who, onBehalf: who }.abi_encode(), assets)
        }
    };
    // If the network can't say, the wallet still gets the call: it checks for itself before signing.
    if attempt(v.chain, who, to, data.clone(), None).await == Outcome::Refused {
        let (shares, assets) = held(v, who).await.ok_or_else(unread)?;
        if asked > assets {
            return Err(Error::invalid(format!("You have {:.2} USDC in {}. To take all of it, choose Everything.", (usdc(assets) * 100.0).floor() / 100.0, v.name)));
        }
        let now = withdrawable(v, who, shares, assets).await.ok_or_else(unread)?;
        return Err(Error::conflict(if now.is_zero() {
            format!("{} has no cash to pay out right now, because it's all lent out. Your money is still in the vault. Try again later.", v.name)
        } else {
            format!("{} can pay out up to {:.2} USDC right now, because the rest is lent out. Withdraw that much, then try again later.", v.name, usdc(now))
        }));
    }
    let mut out = calls(v.chain, vec![Call { to: v.address.into(), data: hex0x(data), value: "0".into() }]);
    out["amount"] = json!(usdc(asked));
    Ok(out)
}
