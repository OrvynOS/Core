//! NFTs on BNB Chain, for wallets holding a Binance Agent ID (.ai): the Orvyn NFT launchpad (make a
//! collection, free; mint free, at a fixed price or at a rising price, in BNB; a creator can ask for
//! a number of Orvyn Points to mint), the NFT market (list, buy, offer, accept; 2% to Orvyn plus the
//! creator's royalty) and Orvyn Genesis (1,111 NFTs in ORVYN at a rising price, for wallets with
//! 1,000 Orvyn Points, open once ORVYN is set).
//!
//! Orvyn reads their events into its database (`sync`, every minute, or `record_tx` right after a
//! transaction), hosts collection metadata (`nft_drafts`) and Genesis's, and builds each call for the
//! person's Agentic Wallet: their own AI agent runs it with `baw contract-call`.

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
    interface INftLaunchpad {
        struct Config {
            uint8 mode;
            uint64 maxSupply;
            uint64 maxPerWallet;
            uint64 mintStart;
            uint64 mintEnd;
            uint256 price;
            uint256 step;
            uint96 royaltyBps;
            uint256 minPoints;
            string baseURI;
        }
        function create(string name, string symbol, Config c, address creator) external returns (address);
        event CollectionCreated(address indexed collection, address indexed creator, address indexed by, string name, string symbol, uint64 maxSupply, uint256 price);
    }

    #[sol(rpc)]
    interface INftCollection {
        function mint(uint64 quantity) external payable;
        function costOf(uint64 quantity) external view returns (uint256);
        function mode() external view returns (uint8);
        function step() external view returns (uint256);
        function minPoints() external view returns (uint256);
        function setApprovalForAll(address operator, bool approved) external;
        function isApprovedForAll(address owner, address operator) external view returns (bool);
        event Minted(address indexed to, uint256 firstId, uint64 quantity, uint256 paid);
        event Transfer(address indexed from, address indexed to, uint256 indexed tokenId);
    }

    #[sol(rpc)]
    interface IGenesis {
        function mint(uint256 quantity, uint256 maxCost) external;
        function costOf(uint256 quantity) external view returns (uint256);
        function orvyn() external view returns (address);
        function totalMinted() external view returns (uint256);
        event Minted(address indexed to, uint256 firstId, uint256 quantity, uint256 paid);
    }

    #[sol(rpc)]
    interface IErc20Approve {
        function approve(address spender, uint256 amount) external returns (bool);
        function allowance(address owner, address spender) external view returns (uint256);
    }

    #[sol(rpc)]
    interface INftMarket {
        function list(address nft, uint256 tokenId, uint256 price, uint64 expiresAt) external returns (uint256);
        function cancelListing(uint256 id) external;
        function buy(uint256 id) external payable;
        function makeOffer(address nft, uint256 tokenId, uint64 expiresAt) external payable returns (uint256);
        function cancelOffer(uint256 id) external;
        function acceptOffer(uint256 id) external;
        function withdraw() external;
        event Listed(uint256 indexed id, address indexed seller, address indexed nft, uint256 tokenId, uint256 price, uint64 expiresAt);
        event ListingCancelled(uint256 indexed id);
        event Sold(uint256 indexed id, address indexed buyer, address indexed seller, address nft, uint256 tokenId, uint256 price, uint256 fee, uint256 royalty);
        event OfferMade(uint256 indexed id, address indexed buyer, address indexed nft, uint256 tokenId, uint256 amount, uint64 expiresAt);
        event OfferCancelled(uint256 indexed id);
        event OfferAccepted(uint256 indexed id, address indexed seller, address indexed buyer, address nft, uint256 tokenId, uint256 amount, uint256 fee, uint256 royalty);
    }
}

pub const GENESIS_SUPPLY: i64 = 1111;
pub const GENESIS_MIN_POINTS: i64 = 1000;
const GENESIS_FIRST: u128 = 11_000_000_000_000_000_000;
const GENESIS_STEP: u128 = 44_000_000_000_000_000_000;

fn env_address(key: &str, default: &str) -> Option<Address> {
    let v = std::env::var(key).unwrap_or_else(|_| default.to_string());
    let v = v.trim();
    if v.is_empty() || v == "off" { None } else { v.parse().ok() }
}

pub fn launchpad() -> Option<Address> {
    env_address("ORVYN_NFT_LAUNCHPAD", "0x41C0a4C1AC7fbCed4F563973b675b65a78A78b6B")
}

pub fn market() -> Option<Address> {
    env_address("ORVYN_NFT_MARKET", "0x3D4A98817E85fb29fadd77D3bbFa02f26844F8c5")
}

pub fn genesis() -> Option<Address> {
    env_address("ORVYN_GENESIS", "0x982AF7a6aad7f0195e84C21001B2147a7AD9E2D7")
}

fn from_block() -> u64 {
    std::env::var("ORVYN_NFT_FROM_BLOCK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(138_015_000)
}

fn addr(a: Address) -> String {
    format!("{a:#x}")
}

fn parse(a: &str, what: &str) -> Result<Address> {
    a.trim().parse().map_err(|_| Error::invalid(format!("{what}: a BNB Chain address, 0x…")))
}

fn wei(v: &Value, what: &str) -> Result<U256> {
    let s = match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Null => "0".into(),
        _ => return Err(Error::invalid(format!("{what}: an amount in wei, as a string"))),
    };
    s.parse().map_err(|_| Error::invalid(format!("{what}: an amount in wei, as a string")))
}

/// BNB in wei from a decimal string like "0.05".
pub fn bnb_to_wei(s: &str) -> Result<U256> {
    let s = s.trim();
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    if whole.is_empty() && frac.is_empty() || !whole.chars().all(|c| c.is_ascii_digit()) || !frac.chars().all(|c| c.is_ascii_digit()) || frac.len() > 18 {
        return Err(Error::invalid("An amount of BNB like 0.05."));
    }
    let digits = format!("{}{:0<18}", if whole.is_empty() { "0" } else { whole }, frac);
    digits.parse().map_err(|_| Error::invalid("An amount of BNB like 0.05."))
}

// ---------- Genesis ----------

/// The price of the nth Genesis (1-based), in ORVYN wei.
pub fn genesis_price(n: u64) -> U256 {
    U256::from(GENESIS_FIRST) + U256::from(GENESIS_STEP) * U256::from(n.saturating_sub(1))
}

/// What the next `q` Genesis cost after `minted`.
pub fn genesis_cost(minted: u64, q: u64) -> U256 {
    if q == 0 {
        return U256::ZERO;
    }
    let (q, m) = (U256::from(q), U256::from(minted));
    q * U256::from(GENESIS_FIRST) + U256::from(GENESIS_STEP) * (q * m + q * (q - U256::from(1)) / U256::from(2))
}

/// Genesis's row, so it shows before anyone mints.
async fn ensure_genesis() -> Result<()> {
    let Some(g) = genesis() else { return Ok(()) };
    sqlx::query(
        "insert into nft_collections (address, kind, creator, made_by, name, symbol, max_supply, mode, price, step, currency, min_points, block)
         values ($1, 'genesis', 'orvyn', 'orvyn', 'Orvyn Genesis', 'GENESIS', $2, 2, $3, $4, 'ORVYN', $5, 0) on conflict (address) do nothing",
    )
    .bind(addr(g))
    .bind(GENESIS_SUPPLY)
    .bind(GENESIS_FIRST.to_string())
    .bind(GENESIS_STEP.to_string())
    .bind(GENESIS_MIN_POINTS)
    .execute(db())
    .await?;
    Ok(())
}

/// The ORVYN token Genesis takes, once it's set on chain (None: minting hasn't opened).
pub async fn genesis_orvyn() -> Result<Option<Address>> {
    let Some(g) = genesis() else { return Ok(None) };
    let o = IGenesis::new(g, evm::bsc()).orvyn().call().await.map_err(evm::rpc_error)?;
    Ok((o != Address::ZERO).then_some(o))
}

pub async fn genesis_status() -> Result<Value> {
    ensure_genesis().await?;
    let Some(g) = genesis() else { return Ok(Value::Null) };
    let minted: i64 = sqlx::query_scalar("select minted from nft_collections where address = $1").bind(addr(g)).fetch_one(db()).await?;
    let orvyn = genesis_orvyn().await.ok().flatten();
    Ok(json!({
        "address": addr(g),
        "name": "Orvyn Genesis",
        "supply": GENESIS_SUPPLY,
        "minted": minted,
        "open": orvyn.is_some(),
        "orvyn": orvyn.map(addr),
        "currency": "ORVYN",
        "nextPrice": genesis_price(minted as u64 + 1).to_string(),
        "lastPrice": genesis_price(GENESIS_SUPPLY as u64).to_string(),
        "firstPrice": GENESIS_FIRST.to_string(),
        "step": GENESIS_STEP.to_string(),
        "minPoints": GENESIS_MIN_POINTS,
        "image": format!("{}/nft/genesis/{}.svg", api_base(), minted.max(0) + 1),
    }))
}

fn api_base() -> String {
    std::env::var("ORVYN_API_PUBLIC_URL").ok().map(|v| v.trim_end_matches('/').to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| "https://api.orvyn.cash".into())
}

/// Genesis artwork, made in code: one of 1,111 constellations of light-blue points on black, each
/// seeded by its number.
pub fn genesis_svg(id: u64) -> String {
    let mut seed = alloy::primitives::keccak256(format!("orvyn-genesis-{id}").as_bytes()).0.to_vec();
    let mut next = move || {
        if seed.len() < 2 {
            seed = alloy::primitives::keccak256(&seed).0.to_vec();
        }
        let v = u16::from_be_bytes([seed[0], seed[1]]);
        seed.drain(..2);
        v
    };
    let n = 7 + (next() % 9) as usize;
    let pts: Vec<(u16, u16)> = (0..n).map(|_| (120 + next() % 760, 140 + next() % 640)).collect();
    let mut lines = String::new();
    for w in pts.windows(2) {
        lines.push_str(&format!("<line x1='{}' y1='{}' x2='{}' y2='{}' stroke='#9fd3ff' stroke-opacity='0.35' stroke-width='2'/>", w[0].0, w[0].1, w[1].0, w[1].1));
    }
    let dots: String = pts.iter().enumerate().map(|(i, (x, y))| format!("<circle cx='{x}' cy='{y}' r='{}' fill='{}'/>", if i == 0 { 14 } else { 6 + i % 4 }, if i == 0 { "#ffffff" } else { "#9fd3ff" })).collect();
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1000 1000'><rect width='1000' height='1000' fill='#000000'/>{lines}{dots}<text x='60' y='940' fill='#ffffff' font-family='monospace' font-size='34'>ORVYN GENESIS</text><text x='940' y='940' fill='#9fd3ff' font-family='monospace' font-size='34' text-anchor='end'>#{id}</text></svg>"
    )
}

pub fn genesis_meta(id: u64) -> Result<Value> {
    if id == 0 || id > GENESIS_SUPPLY as u64 {
        return Err(Error::not_found("No such Genesis."));
    }
    Ok(json!({
        "name": format!("Orvyn Genesis #{id}"),
        "description": "One of 1,111 Orvyn Genesis NFTs, minted by wallets holding a Binance Agent ID with 1,000 Orvyn Points.",
        "image": format!("{}/nft/genesis/{id}.svg", api_base()),
        "attributes": [{ "trait_type": "Number", "value": id }, { "trait_type": "Price in ORVYN", "value": (genesis_price(id) / U256::from(10u128.pow(18))).to::<u64>() }],
    }))
}

// ---------- metadata Orvyn hosts for launchpad collections ----------

/// Save a collection's look before it's made; its base URI points at Orvyn.
pub async fn draft(account: &str, wallet: &str, name: &str, symbol: &str, description: &str, image: &str) -> Result<Value> {
    let (name, symbol, image) = (name.trim(), symbol.trim(), image.trim());
    if name.is_empty() || name.chars().count() > 60 || symbol.is_empty() || symbol.chars().count() > 12 {
        return Err(Error::invalid("A name (up to 60 characters) and a symbol (up to 12)."));
    }
    if !(image.starts_with("https://") || image.starts_with("ipfs://")) || image.len() > 500 {
        return Err(Error::invalid("image: an https:// or ipfs:// address of the collection's picture."));
    }
    if description.chars().count() > 1000 {
        return Err(Error::invalid("description: up to 1,000 characters."));
    }
    let id = crate::lifecycle::uuid_v4();
    sqlx::query("insert into nft_drafts (id, account, wallet, name, symbol, description, image) values ($1, $2, $3, $4, $5, $6, $7)")
        .bind(&id)
        .bind(account.to_lowercase())
        .bind(wallet.to_lowercase())
        .bind(name)
        .bind(symbol)
        .bind(description.trim())
        .bind(image)
        .execute(db())
        .await?;
    Ok(json!({ "draft": id, "baseURI": format!("{}/nft/meta/{id}/", api_base()) }))
}

pub async fn draft_meta(draft: &str, id: u64) -> Result<Value> {
    let row: Option<(String, String, String)> = sqlx::query_as("select name, description, image from nft_drafts where id = $1").bind(draft).fetch_optional(db()).await?;
    let (name, description, image) = row.ok_or_else(|| Error::not_found("No such collection."))?;
    Ok(json!({ "name": format!("{name} #{id}"), "description": description, "image": image }))
}

// ---------- calls for the Agentic Wallet ----------

async fn from_wallet(account: &str) -> Result<String> {
    crate::points_chain::wallet_for(account).await?.ok_or_else(|| Error::forbidden("Link your Binance Agent ID first: only the wallet that holds it can use Orvyn's NFTs and launcher."))
}

/// One call for the person's Agentic Wallet. `action` and its fields:
/// - create: name, symbol, description, image, mode (free | fixed | rising), price (BNB), step (BNB),
///   maxSupply, maxPerWallet, mintStart, mintEnd, royaltyBps, minPoints, creator
/// - mint: collection, quantity · approve: collection (lets the market sell your NFTs)
/// - list: collection, tokenId, price (BNB), expiresAt · cancelListing / buy: id
/// - offer: collection, tokenId, amount (BNB), expiresAt · cancelOffer / acceptOffer: id · withdraw
/// - genesisApprove: quantity · genesisMint: quantity
pub async fn call(account: &str, b: &Value) -> Result<Value> {
    let wallet = from_wallet(account).await?;
    let from = Some(wallet.as_str());
    let s = |k: &str| b[k].as_str().map(str::trim).unwrap_or("").to_string();
    let n = |k: &str| b[k].as_u64().or_else(|| b[k].as_str().and_then(|v| v.trim().parse().ok())).unwrap_or(0);
    let bnb = |k: &str| -> Result<U256> {
        match &b[k] {
            Value::Null => Ok(U256::ZERO),
            Value::String(v) if v.trim().is_empty() => Ok(U256::ZERO),
            Value::String(v) => bnb_to_wei(v),
            Value::Number(v) => bnb_to_wei(&v.to_string()),
            _ => Err(Error::invalid(format!("{k}: an amount of BNB like 0.05"))),
        }
    };
    let market = || market().ok_or_else(|| Error::unavailable("The NFT market isn't on chain."));
    match b["action"].as_str().unwrap_or("") {
        "create" => {
            let pad = launchpad().ok_or_else(|| Error::unavailable("The NFT launchpad isn't on chain."))?;
            let d = draft(account, &wallet, &s("name"), &s("symbol"), &s("description"), &s("image")).await?;
            let mode: u8 = match s("mode").as_str() {
                "" | "free" => 0,
                "fixed" => 1,
                "rising" => 2,
                _ => return Err(Error::invalid("mode: free, fixed or rising.")),
            };
            let (price, step) = (bnb("price")?, bnb("step")?);
            match mode {
                0 if !price.is_zero() || !step.is_zero() => return Err(Error::invalid("A free collection has no price.")),
                1 if price.is_zero() || !step.is_zero() => return Err(Error::invalid("A fixed price needs a price, and no step.")),
                2 if step.is_zero() => return Err(Error::invalid("A rising price needs a step: how much more each next NFT costs.")),
                _ => {}
            }
            let max_supply = n("maxSupply");
            if max_supply == 0 || max_supply > 100_000 {
                return Err(Error::invalid("maxSupply: 1 to 100,000."));
            }
            let royalty = n("royaltyBps");
            if royalty > 1000 {
                return Err(Error::invalid("royaltyBps: at most 1000 (10%)."));
            }
            let creator = match s("creator").as_str() {
                "" => Address::ZERO,
                c => parse(c, "creator")?,
            };
            let start = match n("mintStart") {
                0 => chrono::Utc::now().timestamp() as u64,
                t => t,
            };
            let c = INftLaunchpad::Config {
                mode,
                maxSupply: max_supply,
                maxPerWallet: n("maxPerWallet"),
                mintStart: start,
                mintEnd: n("mintEnd"),
                price,
                step,
                royaltyBps: alloy::primitives::Uint::from(royalty),
                minPoints: U256::from(n("minPoints")),
                baseURI: d["baseURI"].as_str().unwrap_or_default().to_string(),
            };
            let data = INftLaunchpad::createCall { name: s("name"), symbol: s("symbol"), c, creator }.abi_encode();
            let mut v = agentic_call(pad, data, U256::ZERO, from, "Make your NFT collection (free)");
            v["draft"] = d["draft"].clone();
            Ok(v)
        }
        "mint" => {
            let col = parse(&s("collection"), "collection")?;
            let q = n("quantity").max(1);
            let cost = INftCollection::new(col, evm::bsc()).costOf(q).call().await.map_err(evm::rpc_error)?;
            Ok(agentic_call(col, INftCollection::mintCall { quantity: q }.abi_encode(), cost, from, &format!("Mint {q} NFT(s)")))
        }
        "approve" => {
            let col = parse(&s("collection"), "collection")?;
            Ok(agentic_call(col, INftCollection::setApprovalForAllCall { operator: market()?, approved: true }.abi_encode(), U256::ZERO, from, "Let the Orvyn NFT market sell this collection's NFTs for you"))
        }
        "list" => {
            let (col, price) = (parse(&s("collection"), "collection")?, bnb("price")?);
            if price.is_zero() {
                return Err(Error::invalid("price: an amount of BNB like 0.05."));
            }
            let data = INftMarket::listCall { nft: col, tokenId: wei(&b["tokenId"], "tokenId")?, price, expiresAt: n("expiresAt") }.abi_encode();
            Ok(agentic_call(market()?, data, U256::ZERO, from, "List your NFT"))
        }
        "cancelListing" => Ok(agentic_call(market()?, INftMarket::cancelListingCall { id: U256::from(n("id")) }.abi_encode(), U256::ZERO, from, "Cancel your listing")),
        "buy" => {
            let id = n("id") as i64;
            let price: Option<String> = sqlx::query_scalar("select price from nft_listings where id = $1 and state = 'active'").bind(id).fetch_optional(db()).await?;
            let price: U256 = price.ok_or_else(|| Error::not_found("That listing isn't for sale."))?.parse().unwrap_or_default();
            Ok(agentic_call(market()?, INftMarket::buyCall { id: U256::from(id) }.abi_encode(), price, from, "Buy this NFT"))
        }
        "offer" => {
            let (col, amount) = (parse(&s("collection"), "collection")?, bnb("amount")?);
            if amount.is_zero() {
                return Err(Error::invalid("amount: an amount of BNB like 0.05."));
            }
            let data = INftMarket::makeOfferCall { nft: col, tokenId: wei(&b["tokenId"], "tokenId")?, expiresAt: n("expiresAt") }.abi_encode();
            Ok(agentic_call(market()?, data, amount, from, "Make an offer (the BNB is held until it's accepted or you cancel)"))
        }
        "cancelOffer" => Ok(agentic_call(market()?, INftMarket::cancelOfferCall { id: U256::from(n("id")) }.abi_encode(), U256::ZERO, from, "Cancel your offer and take your BNB back")),
        "acceptOffer" => Ok(agentic_call(market()?, INftMarket::acceptOfferCall { id: U256::from(n("id")) }.abi_encode(), U256::ZERO, from, "Sell your NFT to this offer")),
        "withdraw" => Ok(agentic_call(market()?, INftMarket::withdrawCall {}.abi_encode(), U256::ZERO, from, "Withdraw BNB the market kept for you")),
        "genesisApprove" | "genesisMint" => {
            let g = genesis().ok_or_else(|| Error::unavailable("Orvyn Genesis isn't on chain."))?;
            let orvyn = genesis_orvyn().await?.ok_or_else(|| Error::unavailable("Orvyn Genesis opens once ORVYN is live."))?;
            let q = n("quantity").max(1);
            let minted: u64 = IGenesis::new(g, evm::bsc()).totalMinted().call().await.map_err(evm::rpc_error)?.try_into().unwrap_or(0);
            if minted + q > GENESIS_SUPPLY as u64 {
                return Err(Error::invalid(format!("Only {} Genesis are left.", GENESIS_SUPPLY as u64 - minted.min(GENESIS_SUPPLY as u64))));
            }
            // room for a few mints landing first
            let max = genesis_cost(minted + 5, q);
            if b["action"] == "genesisApprove" {
                Ok(agentic_call(orvyn, IErc20Approve::approveCall { spender: g, amount: max }.abi_encode(), U256::ZERO, from, "Let Orvyn Genesis take the ORVYN for your mint"))
            } else {
                Ok(agentic_call(g, IGenesis::mintCall { quantity: U256::from(q), maxCost: max }.abi_encode(), U256::ZERO, from, &format!("Mint {q} Orvyn Genesis (now {} ORVYN)", genesis_cost(minted, q) / U256::from(10u128.pow(18)))))
            }
        }
        other => Err(Error::invalid(format!("Unknown action {other:?}."))),
    }
}

// ---------- reading the chain ----------

fn main_topics() -> Vec<B256> {
    vec![
        INftLaunchpad::CollectionCreated::SIGNATURE_HASH,
        INftMarket::Listed::SIGNATURE_HASH,
        INftMarket::ListingCancelled::SIGNATURE_HASH,
        INftMarket::Sold::SIGNATURE_HASH,
        INftMarket::OfferMade::SIGNATURE_HASH,
        INftMarket::OfferCancelled::SIGNATURE_HASH,
        INftMarket::OfferAccepted::SIGNATURE_HASH,
    ]
}

fn collection_topics() -> Vec<B256> {
    vec![INftCollection::Minted::SIGNATURE_HASH, INftCollection::Transfer::SIGNATURE_HASH, IGenesis::Minted::SIGNATURE_HASH]
}

async fn collections() -> Result<Vec<Address>> {
    let rows: Vec<String> = sqlx::query_scalar("select address from nft_collections").fetch_all(db()).await?;
    Ok(rows.iter().filter_map(|a| a.parse().ok()).collect())
}

/// Read new events (every minute).
pub async fn sync() -> Result<usize> {
    ensure_genesis().await?;
    let head = evm::bsc().get_block_number().await.map_err(evm::rpc_error)?;
    let main: Vec<Address> = [launchpad(), market()].into_iter().flatten().collect();
    let (logs, reached) = chain_scan::logs("nft:main", &main, &main_topics(), from_block(), head).await?;
    let mut seen = 0;
    for l in &logs {
        seen += ingest(l).await? as usize;
    }
    chain_scan::set_cursor("nft:main", reached).await?;
    // collections, up to where the launchpad was read (so none is missed)
    let (logs, reached2) = chain_scan::logs("nft:collections", &collections().await?, &collection_topics(), from_block(), reached).await?;
    for l in &logs {
        seen += ingest(l).await? as usize;
    }
    chain_scan::set_cursor("nft:collections", reached2).await?;
    Ok(seen)
}

/// Record a transaction's NFT events right away.
pub async fn record_tx(hash: &str) -> Result<Value> {
    ensure_genesis().await?;
    let h: B256 = hash.trim().parse().map_err(|_| Error::invalid("txHash: the transaction hash, 0x…"))?;
    let receipt = evm::bsc().get_transaction_receipt(h).await.map_err(evm::rpc_error)?.ok_or_else(|| Error::not_found("That transaction isn't on BNB Chain yet. Try again in a few seconds."))?;
    if !receipt.status() {
        return Err(Error::invalid("That transaction failed on chain."));
    }
    let mut ours: Vec<Address> = [launchpad(), market()].into_iter().flatten().collect();
    let mut found = 0;
    // a collection made in this transaction counts too
    for pass in 0..2 {
        if pass == 1 {
            ours.extend(collections().await?);
        }
        for l in receipt.inner.logs() {
            let known = ours.contains(&l.address());
            let main = [launchpad(), market()].into_iter().flatten().any(|a| a == l.address());
            if known && (pass == 0) == main && ingest(l).await? {
                found += 1;
            }
        }
    }
    Ok(json!({ "recorded": found }))
}

fn s256(v: U256) -> String {
    v.to_string()
}

async fn activity(log: &Log, kind: &str, wallet: Address, nft: Address, token: Option<U256>, quantity: u64, amount: U256, currency: &str) -> Result<()> {
    sqlx::query("insert into nft_activity (tx, log_index, kind, wallet, nft, token_id, quantity, amount, currency, block) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) on conflict do nothing")
        .bind(log.transaction_hash.map(|h| format!("{h:#x}")).unwrap_or_default())
        .bind(log.log_index.unwrap_or(0) as i32)
        .bind(kind)
        .bind(addr(wallet))
        .bind(addr(nft))
        .bind(token.map(s256))
        .bind(quantity as i64)
        .bind(s256(amount))
        .bind(currency)
        .bind(log.block_number.unwrap_or(0) as i64)
        .execute(db())
        .await?;
    Ok(())
}

/// Store one event (from `sync`, `record_tx` or a test).
pub async fn ingest(log: &Log) -> Result<bool> {
    let block = log.block_number.unwrap_or(0) as i64;
    let at = log.address();
    let Some(t) = log.topic0().copied() else { return Ok(false) };
    let bad = |e: alloy::sol_types::Error| Error::internal(format!("NFT event: {e}"));
    if t == INftLaunchpad::CollectionCreated::SIGNATURE_HASH {
        let e = INftLaunchpad::CollectionCreated::decode_log_data(log.data()).map_err(bad)?;
        let c = INftCollection::new(e.collection, evm::bsc());
        let mode = c.mode().call().await.unwrap_or(0);
        let step = c.step().call().await.unwrap_or_default();
        let min_points: i64 = c.minPoints().call().await.unwrap_or_default().try_into().unwrap_or(0);
        let draft: Option<String> = sqlx::query_scalar("select id from nft_drafts where wallet = $1 and name = $2 and symbol = $3 order by created_at desc limit 1")
            .bind(addr(e.by))
            .bind(&e.name)
            .bind(&e.symbol)
            .fetch_optional(db())
            .await?;
        let n = sqlx::query(
            "insert into nft_collections (address, creator, made_by, name, symbol, max_supply, mode, price, step, min_points, draft, block)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) on conflict (address) do nothing",
        )
        .bind(addr(e.collection))
        .bind(addr(e.creator))
        .bind(addr(e.by))
        .bind(&e.name)
        .bind(&e.symbol)
        .bind(e.maxSupply as i64)
        .bind(mode as i16)
        .bind(s256(e.price))
        .bind(s256(step))
        .bind(min_points)
        .bind(draft)
        .bind(block)
        .execute(db())
        .await?;
        return Ok(n.rows_affected() > 0);
    }
    if t == INftCollection::Transfer::SIGNATURE_HASH {
        // ERC-721: from, to and the token id are all topics
        let topics = log.topics();
        if topics.len() != 4 {
            return Ok(false);
        }
        let to = Address::from_word(topics[2]);
        let id = U256::from_be_bytes(topics[3].0);
        sqlx::query("insert into nft_tokens (collection, token_id, owner) values ($1, $2, $3) on conflict (collection, token_id) do update set owner = excluded.owner, updated_at = now()")
            .bind(addr(at))
            .bind(s256(id))
            .bind(addr(to))
            .execute(db())
            .await?;
        return Ok(true);
    }
    if t == INftCollection::Minted::SIGNATURE_HASH || t == IGenesis::Minted::SIGNATURE_HASH {
        let (to, q, paid, currency) = if t == IGenesis::Minted::SIGNATURE_HASH {
            let e = IGenesis::Minted::decode_log_data(log.data()).map_err(bad)?;
            (e.to, e.quantity.try_into().unwrap_or(0u64), e.paid, "ORVYN")
        } else {
            let e = INftCollection::Minted::decode_log_data(log.data()).map_err(bad)?;
            (e.to, e.quantity, e.paid, "BNB")
        };
        let tx = log.transaction_hash.map(|h| format!("{h:#x}")).unwrap_or_default();
        let fresh: bool = sqlx::query_scalar("select not exists (select 1 from nft_activity where tx = $1 and log_index = $2)").bind(&tx).bind(log.log_index.unwrap_or(0) as i32).fetch_one(db()).await?;
        if fresh {
            activity(log, "mint", to, at, None, q, paid, currency).await?;
            sqlx::query("update nft_collections set minted = minted + $2 where address = $1").bind(addr(at)).bind(q as i64).execute(db()).await?;
        }
        return Ok(fresh);
    }
    if t == INftMarket::Listed::SIGNATURE_HASH {
        let e = INftMarket::Listed::decode_log_data(log.data()).map_err(bad)?;
        let expires = (e.expiresAt != 0).then(|| chrono::DateTime::from_timestamp(e.expiresAt as i64, 0)).flatten();
        // a new listing replaces the last one for the same NFT (the contract allows one)
        sqlx::query("update nft_listings set state = 'cancelled', updated_at = now() where nft = $1 and token_id = $2 and state = 'active'").bind(addr(e.nft)).bind(s256(e.tokenId)).execute(db()).await?;
        let n = sqlx::query("insert into nft_listings (id, seller, nft, token_id, price, expires_at, block) values ($1, $2, $3, $4, $5, $6, $7) on conflict (id) do nothing")
            .bind(e.id.to::<i64>())
            .bind(addr(e.seller))
            .bind(addr(e.nft))
            .bind(s256(e.tokenId))
            .bind(s256(e.price))
            .bind(expires)
            .bind(block)
            .execute(db())
            .await?;
        return Ok(n.rows_affected() > 0);
    }
    if t == INftMarket::ListingCancelled::SIGNATURE_HASH {
        let e = INftMarket::ListingCancelled::decode_log_data(log.data()).map_err(bad)?;
        sqlx::query("update nft_listings set state = 'cancelled', updated_at = now() where id = $1 and state = 'active'").bind(e.id.to::<i64>()).execute(db()).await?;
        return Ok(true);
    }
    if t == INftMarket::Sold::SIGNATURE_HASH {
        let e = INftMarket::Sold::decode_log_data(log.data()).map_err(bad)?;
        sqlx::query("update nft_listings set state = 'sold', buyer = $2, updated_at = now() where id = $1").bind(e.id.to::<i64>()).bind(addr(e.buyer)).execute(db()).await?;
        activity(log, "buy", e.buyer, e.nft, Some(e.tokenId), 1, e.price, "BNB").await?;
        activity_second(log, "sell", e.seller, e.nft, e.tokenId, e.price).await?;
        owner(e.nft, e.tokenId, e.buyer).await?;
        return Ok(true);
    }
    if t == INftMarket::OfferMade::SIGNATURE_HASH {
        let e = INftMarket::OfferMade::decode_log_data(log.data()).map_err(bad)?;
        let expires = (e.expiresAt != 0).then(|| chrono::DateTime::from_timestamp(e.expiresAt as i64, 0)).flatten();
        let n = sqlx::query("insert into nft_offers (id, buyer, nft, token_id, amount, expires_at, block) values ($1, $2, $3, $4, $5, $6, $7) on conflict (id) do nothing")
            .bind(e.id.to::<i64>())
            .bind(addr(e.buyer))
            .bind(addr(e.nft))
            .bind(s256(e.tokenId))
            .bind(s256(e.amount))
            .bind(expires)
            .bind(block)
            .execute(db())
            .await?;
        return Ok(n.rows_affected() > 0);
    }
    if t == INftMarket::OfferCancelled::SIGNATURE_HASH {
        let e = INftMarket::OfferCancelled::decode_log_data(log.data()).map_err(bad)?;
        sqlx::query("update nft_offers set state = 'cancelled', updated_at = now() where id = $1").bind(e.id.to::<i64>()).execute(db()).await?;
        return Ok(true);
    }
    if t == INftMarket::OfferAccepted::SIGNATURE_HASH {
        let e = INftMarket::OfferAccepted::decode_log_data(log.data()).map_err(bad)?;
        sqlx::query("update nft_offers set state = 'accepted', seller = $2, updated_at = now() where id = $1").bind(e.id.to::<i64>()).bind(addr(e.seller)).execute(db()).await?;
        sqlx::query("update nft_listings set state = 'cancelled', updated_at = now() where nft = $1 and token_id = $2 and state = 'active'").bind(addr(e.nft)).bind(s256(e.tokenId)).execute(db()).await?;
        activity(log, "buy", e.buyer, e.nft, Some(e.tokenId), 1, e.amount, "BNB").await?;
        activity_second(log, "sell", e.seller, e.nft, e.tokenId, e.amount).await?;
        owner(e.nft, e.tokenId, e.buyer).await?;
        return Ok(true);
    }
    Ok(false)
}

/// The seller's side of a sale (same log, stored apart).
async fn activity_second(log: &Log, kind: &str, wallet: Address, nft: Address, token: U256, amount: U256) -> Result<()> {
    sqlx::query("insert into nft_activity (tx, log_index, kind, wallet, nft, token_id, quantity, amount, currency, block) values ($1, $2, $3, $4, $5, $6, 1, $7, 'BNB', $8) on conflict do nothing")
        .bind(log.transaction_hash.map(|h| format!("{h:#x}")).unwrap_or_default())
        .bind(-(log.log_index.unwrap_or(0) as i32) - 1)
        .bind(kind)
        .bind(addr(wallet))
        .bind(addr(nft))
        .bind(s256(token))
        .bind(s256(amount))
        .bind(log.block_number.unwrap_or(0) as i64)
        .execute(db())
        .await?;
    Ok(())
}

async fn owner(nft: Address, token: U256, to: Address) -> Result<()> {
    sqlx::query("insert into nft_tokens (collection, token_id, owner) values ($1, $2, $3) on conflict (collection, token_id) do update set owner = excluded.owner, updated_at = now()")
        .bind(addr(nft))
        .bind(s256(token))
        .bind(addr(to))
        .execute(db())
        .await?;
    Ok(())
}

// ---------- views ----------

type CollectionRow = (String, String, String, String, String, i64, i16, String, String, String, i64, i64, Option<String>, chrono::DateTime<chrono::Utc>);
const COLLECTION: &str = "select c.address, c.kind, c.creator, c.name, c.symbol, c.max_supply, c.mode, c.price, c.step, c.currency, c.min_points, c.minted, d.image, c.created_at from nft_collections c left join nft_drafts d on d.id = c.draft";

const MODES: [&str; 3] = ["free", "fixed", "rising"];

fn collection_json(r: CollectionRow) -> Value {
    let (address, kind, creator, name, symbol, max, mode, price, step, currency, min_points, minted, image, created) = r;
    let image = if kind == "genesis" { Some(format!("{}/nft/genesis/{}.svg", api_base(), minted + 1)) } else { image };
    let p: U256 = price.parse().unwrap_or_default();
    let st: U256 = step.parse().unwrap_or_default();
    json!({
        "address": address, "kind": kind, "creator": creator, "name": name, "symbol": symbol, "image": image,
        "maxSupply": max, "minted": minted, "soldOut": minted >= max,
        "mode": MODES.get(mode as usize).copied().unwrap_or("free"),
        "price": price, "step": step, "nextPrice": (p + st * U256::from(minted.max(0) as u64)).to_string(),
        "currency": currency, "minPoints": min_points, "createdAt": crate::public::iso(created),
    })
}

pub async fn overview() -> Result<Value> {
    ensure_genesis().await?;
    let cols: Vec<CollectionRow> = sqlx::query_as(&format!("{COLLECTION} where c.kind <> 'genesis' order by c.created_at desc limit 60")).fetch_all(db()).await?;
    Ok(json!({
        "contracts": { "launchpad": launchpad().map(addr), "market": market().map(addr), "genesis": genesis().map(addr) },
        "genesis": genesis_status().await?,
        "collections": cols.into_iter().map(collection_json).collect::<Vec<_>>(),
        "listings": listings(None, 60).await?,
        "fees": { "marketBps": 200, "mintBps": 200, "maxRoyaltyBps": 1000 },
    }))
}

async fn listings(nft: Option<&str>, limit: i64) -> Result<Value> {
    type L = (i64, String, String, String, String, Option<chrono::DateTime<chrono::Utc>>, Option<String>, Option<String>);
    let rows: Vec<L> = sqlx::query_as(
        "select l.id, l.seller, l.nft, l.token_id, l.price, l.expires_at, c.name, d.image from nft_listings l
         left join nft_collections c on c.address = l.nft left join nft_drafts d on d.id = c.draft
         where l.state = 'active' and (l.expires_at is null or l.expires_at > now()) and ($1::text is null or l.nft = $1)
           and exists (select 1 from nft_tokens t where t.collection = l.nft and t.token_id = l.token_id and t.owner = l.seller)
         order by l.id desc limit $2",
    )
    .bind(nft)
    .bind(limit)
    .fetch_all(db())
    .await?;
    Ok(json!(rows
        .into_iter()
        .map(|(id, seller, nft, token, price, exp, name, image)| json!({ "id": id, "seller": seller, "nft": nft, "tokenId": token, "price": price, "expiresAt": exp.map(crate::public::iso), "collection": name, "image": image }))
        .collect::<Vec<_>>()))
}

pub async fn collection(address: &str) -> Result<Value> {
    ensure_genesis().await?;
    let a = address.trim().to_lowercase();
    let row: Option<CollectionRow> = sqlx::query_as(&format!("{COLLECTION} where c.address = $1")).bind(&a).fetch_optional(db()).await?;
    let mut v = collection_json(row.ok_or_else(|| Error::not_found("No such collection on Orvyn."))?);
    let tokens: Vec<(String, String)> = sqlx::query_as("select token_id, owner from nft_tokens where collection = $1 order by length(token_id), token_id limit 500").bind(&a).fetch_all(db()).await?;
    v["tokens"] = json!(tokens.into_iter().map(|(id, owner)| json!({ "tokenId": id, "owner": owner })).collect::<Vec<_>>());
    v["listings"] = listings(Some(&a), 200).await?;
    type O = (i64, String, String, String, Option<chrono::DateTime<chrono::Utc>>);
    let offers: Vec<O> = sqlx::query_as("select id, buyer, token_id, amount, expires_at from nft_offers where nft = $1 and state = 'active' and (expires_at is null or expires_at > now()) order by id desc limit 200").bind(&a).fetch_all(db()).await?;
    v["offers"] = json!(offers.into_iter().map(|(id, buyer, token, amount, exp)| json!({ "id": id, "buyer": buyer, "tokenId": token, "amount": amount, "expiresAt": exp.map(crate::public::iso) })).collect::<Vec<_>>());
    Ok(v)
}

/// A person's NFTs and market activity, by the wallet holding their Agent ID.
pub async fn mine(account: &str) -> Result<Value> {
    let Some(wallet) = crate::points_chain::wallet_for(account).await? else {
        return Ok(json!({ "wallet": null, "needsAgentId": true, "tokens": [], "offers": [] }));
    };
    let tokens: Vec<(String, String, Option<String>)> = sqlx::query_as("select t.collection, t.token_id, c.name from nft_tokens t left join nft_collections c on c.address = t.collection where t.owner = $1 order by t.updated_at desc limit 500").bind(&wallet).fetch_all(db()).await?;
    let offers: Vec<(i64, String, String, String)> = sqlx::query_as("select id, nft, token_id, amount from nft_offers where buyer = $1 and state = 'active' order by id desc").bind(&wallet).fetch_all(db()).await?;
    let mut listed: Vec<(i64, String, String, String)> = sqlx::query_as("select id, nft, token_id, price from nft_listings where seller = $1 and state = 'active' order by id desc").bind(&wallet).fetch_all(db()).await?;
    listed.truncate(200);
    Ok(json!({
        "wallet": wallet,
        "tokens": tokens.into_iter().map(|(c, id, name)| json!({ "collection": c, "tokenId": id, "name": name })).collect::<Vec<_>>(),
        "offers": offers.into_iter().map(|(id, nft, token, amount)| json!({ "id": id, "nft": nft, "tokenId": token, "amount": amount })).collect::<Vec<_>>(),
        "listings": listed.into_iter().map(|(id, nft, token, price)| json!({ "id": id, "nft": nft, "tokenId": token, "price": price })).collect::<Vec<_>>(),
    }))
}
