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
        function listMany(address[] nfts, uint256[] tokenIds, uint256[] prices, uint64 expiresAt) external returns (uint256[] memory);
        function cancelListings(uint256[] ids) external;
        function buyMany(uint256[] ids) external payable returns (uint256);
        function makeCollectionOffer(address nft, uint256 price, uint32 quantity, uint64 expiresAt) external payable returns (uint256);
        function cancelCollectionOffer(uint256 id) external;
        function acceptCollectionOffer(uint256 id, uint256 tokenId) external;
        event Listed(uint256 indexed id, address indexed seller, address indexed nft, uint256 tokenId, uint256 price, uint64 expiresAt);
        event ListingCancelled(uint256 indexed id);
        event Sold(uint256 indexed id, address indexed buyer, address indexed seller, address nft, uint256 tokenId, uint256 price, uint256 fee, uint256 royalty);
        event OfferMade(uint256 indexed id, address indexed buyer, address indexed nft, uint256 tokenId, uint256 amount, uint64 expiresAt);
        event OfferCancelled(uint256 indexed id);
        event OfferAccepted(uint256 indexed id, address indexed seller, address indexed buyer, address nft, uint256 tokenId, uint256 amount, uint256 fee, uint256 royalty);
        event CollectionOfferMade(uint256 indexed id, address indexed buyer, address indexed nft, uint256 price, uint32 quantity, uint64 expiresAt);
        event CollectionOfferCancelled(uint256 indexed id, uint256 refunded);
        event CollectionOfferAccepted(uint256 indexed id, address indexed seller, address indexed buyer, address nft, uint256 tokenId, uint256 price, uint256 fee, uint256 royalty);
    }

    #[sol(rpc)]
    interface IErc721Meta {
        function name() external view returns (string);
        function symbol() external view returns (string);
        function tokenURI(uint256 tokenId) external view returns (string);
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
    env_address("ORVYN_NFT_MARKET", "0x64E238Ba6C2E78E2493ce3D591974FfA0807f64E")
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
        "image": GENESIS_UNREVEALED,
        "logo": "https://app.orvyn.cash/brand/genesis-logo.png",
        "banner": "https://app.orvyn.cash/brand/genesis-banner@2x.png",
    }))
}

fn api_base() -> String {
    std::env::var("ORVYN_API_PUBLIC_URL").ok().map(|v| v.trim_end_matches('/').to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| "https://api.orvyn.cash".into())
}

/// The picture every Genesis shows until the reveal.
pub const GENESIS_UNREVEALED: &str = "https://app.orvyn.cash/brand/genesis-unrevealed.png";

/// Genesis reveals after it mints out, by pointing the contract's base URI at the real metadata
/// (the Media & Marketing kit, 10 Orvyn Genesis). Until then Orvyn serves only the placeholder, and
/// the art and traits stay out of Orvyn's code, so nobody can tell which tokens are rare.
/// Collection metadata in the form marketplaces read (OpenSea's contract-level metadata).
pub fn genesis_collection_meta() -> Value {
    json!({
        "name": "Orvyn Genesis",
        "symbol": "GENESIS",
        "description": "1,111 characters drawn in Inklight, the style of the Orvyn Arena cast. The first eight are the cast themselves, one of one. Every image is made by Orvyn's own drawing code: no image models, no stock art. Minted with ORVYN at a rising price (11, then 44 more each) by wallets holding a Binance Agent ID with 1,000 Orvyn Points.",
        "image": "https://app.orvyn.cash/brand/genesis-logo.png",
        "banner_image": "https://app.orvyn.cash/brand/genesis-banner@2x.png",
        "featured_image": GENESIS_UNREVEALED,
        "external_link": format!("https://app.orvyn.cash/nft/{}", genesis().map(addr).unwrap_or_default()),
        "seller_fee_basis_points": 500,
        "fee_recipient": "0x77376209A697dE8CCB9CD1bE1216aeB02F54C886",
    })
}

/// A Genesis token's metadata (ERC-721) before the reveal: its number and the placeholder.
pub fn genesis_meta(id: u64) -> Result<Value> {
    if id == 0 || id > GENESIS_SUPPLY as u64 {
        return Err(Error::not_found("No such Genesis."));
    }
    Ok(json!({
        "name": format!("Orvyn Genesis #{id}"),
        "description": "One of 1,111 Orvyn Genesis characters, drawn in Inklight. Revealed once the collection mints out.",
        "image": GENESIS_UNREVEALED,
        "external_url": format!("https://app.orvyn.cash/nft/{}/{id}", genesis().map(addr).unwrap_or_default()),
        "attributes": [{ "trait_type": "Status", "value": "Unrevealed" }],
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
        "listMany" => {
            let items = b["items"].as_array().ok_or_else(|| Error::invalid("items: a list of { collection, tokenId, price }"))?;
            if items.is_empty() || items.len() > 50 {
                return Err(Error::invalid("items: 1 to 50 NFTs."));
            }
            let (mut nfts, mut ids, mut prices) = (vec![], vec![], vec![]);
            for it in items {
                nfts.push(parse(it["collection"].as_str().unwrap_or(""), "collection")?);
                ids.push(wei(&it["tokenId"], "tokenId")?);
                let p = match &it["price"] {
                    Value::String(v) => bnb_to_wei(v)?,
                    Value::Number(v) => bnb_to_wei(&v.to_string())?,
                    _ => return Err(Error::invalid("price: an amount of BNB like 0.05")),
                };
                if p.is_zero() {
                    return Err(Error::invalid("Every price must be more than 0."));
                }
                prices.push(p);
            }
            let (count, expires) = (nfts.len(), n("expiresAt"));
            let data = INftMarket::listManyCall { nfts, tokenIds: ids, prices, expiresAt: expires }.abi_encode();
            Ok(agentic_call(market()?, data, U256::ZERO, from, &format!("List {count} NFTs")))
        }
        "cancelListings" => {
            let ids: Vec<U256> = b["ids"].as_array().map(|a| a.iter().filter_map(|v| v.as_u64()).map(U256::from).collect()).unwrap_or_default();
            if ids.is_empty() || ids.len() > 50 {
                return Err(Error::invalid("ids: 1 to 50 listing ids."));
            }
            let count = ids.len();
            Ok(agentic_call(market()?, INftMarket::cancelListingsCall { ids }.abi_encode(), U256::ZERO, from, &format!("Cancel {count} listings")))
        }
        "sweep" => {
            // the cheapest live listings of a collection, not your own
            let col = s("collection").to_lowercase();
            let count = n("count").clamp(1, 50) as i64;
            let max_each = match &b["maxPrice"] {
                Value::Null => None,
                Value::String(v) if v.trim().is_empty() => None,
                Value::String(v) => Some(bnb_to_wei(v)?),
                Value::Number(v) => Some(bnb_to_wei(&v.to_string())?),
                _ => None,
            };
            let rows: Vec<(i64, String)> = sqlx::query_as(&format!("select l.id, l.price from nft_listings l where l.nft = $1 and l.seller <> $2 and {LIVE} order by l.price::numeric asc limit $3"))
                .bind(&col)
                .bind(&wallet)
                .bind(count)
                .fetch_all(db())
                .await?;
            let picked: Vec<(i64, U256)> = rows.into_iter().map(|(id, p)| (id, p.parse().unwrap_or_default())).filter(|(_, p)| max_each.is_none_or(|m| *p <= m)).collect();
            if picked.is_empty() {
                return Err(Error::not_found("Nothing for sale in this collection at that price."));
            }
            let total = picked.iter().fold(U256::ZERO, |a, (_, p)| a + *p);
            let ids: Vec<U256> = picked.iter().map(|(id, _)| U256::from(*id as u64)).collect();
            let mut v = agentic_call(market()?, INftMarket::buyManyCall { ids }.abi_encode(), total, from, &format!("Buy the {} cheapest NFTs (any already sold are skipped and their BNB sent back)", picked.len()));
            v["listings"] = json!(picked.iter().map(|(id, p)| json!({ "id": id, "price": p.to_string() })).collect::<Vec<_>>());
            Ok(v)
        }
        "buyMany" => {
            // these listings, paid together (any gone by then are skipped and refunded)
            let ids: Vec<i64> = b["ids"].as_array().map(|a| a.iter().filter_map(|v| v.as_i64()).collect()).unwrap_or_default();
            if ids.is_empty() || ids.len() > 50 {
                return Err(Error::invalid("ids: 1 to 50 listing ids."));
            }
            let rows: Vec<(i64, String)> = sqlx::query_as(&format!("select l.id, l.price from nft_listings l where l.id = any($1) and l.seller <> $2 and {LIVE}"))
                .bind(&ids)
                .bind(&wallet)
                .fetch_all(db())
                .await?;
            if rows.is_empty() {
                return Err(Error::not_found("Those NFTs aren't for sale any more."));
            }
            let total = rows.iter().fold(U256::ZERO, |a, (_, p)| a + p.parse::<U256>().unwrap_or_default());
            let ids: Vec<U256> = rows.iter().map(|(id, _)| U256::from(*id as u64)).collect();
            Ok(agentic_call(market()?, INftMarket::buyManyCall { ids }.abi_encode(), total, from, &format!("Buy {} NFTs (any already sold are skipped and their BNB sent back)", rows.len())))
        }
        "collectionOffer" => {
            let col = parse(&s("collection"), "collection")?;
            let price = bnb("price")?;
            let q = n("quantity").max(1);
            if price.is_zero() || q > 1000 {
                return Err(Error::invalid("A price per NFT in BNB, and a quantity of 1 to 1,000."));
            }
            let data = INftMarket::makeCollectionOfferCall { nft: col, price, quantity: q as u32, expiresAt: n("expiresAt") }.abi_encode();
            Ok(agentic_call(market()?, data, price * U256::from(q), from, &format!("Offer for {q} NFT(s) of this collection (the BNB is held until they're sold to you or you cancel)")))
        }
        "acceptCollectionOffer" => {
            let data = INftMarket::acceptCollectionOfferCall { id: U256::from(n("id")), tokenId: wei(&b["tokenId"], "tokenId")? }.abi_encode();
            Ok(agentic_call(market()?, data, U256::ZERO, from, "Sell your NFT to this collection offer"))
        }
        "cancelCollectionOffer" => Ok(agentic_call(market()?, INftMarket::cancelCollectionOfferCall { id: U256::from(n("id")) }.abi_encode(), U256::ZERO, from, "Cancel your collection offer and take back what's left")),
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
        INftMarket::CollectionOfferMade::SIGNATURE_HASH,
        INftMarket::CollectionOfferCancelled::SIGNATURE_HASH,
        INftMarket::CollectionOfferAccepted::SIGNATURE_HASH,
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

fn tx_of(log: &Log) -> String {
    log.transaction_hash.map(|h| format!("{h:#x}")).unwrap_or_default()
}

/// One line of activity: a mint, a buy or a sell (`counterparty`: the other side of a sale).
#[allow(clippy::too_many_arguments)]
async fn activity(log: &Log, index: i32, kind: &str, wallet: Address, counterparty: Option<Address>, nft: Address, token: Option<U256>, quantity: u64, amount: U256, currency: &str) -> Result<bool> {
    let n = sqlx::query("insert into nft_activity (tx, log_index, kind, wallet, counterparty, nft, token_id, quantity, amount, currency, block) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) on conflict do nothing")
        .bind(tx_of(log))
        .bind(index)
        .bind(kind)
        .bind(addr(wallet))
        .bind(counterparty.map(addr))
        .bind(addr(nft))
        .bind(token.map(s256))
        .bind(quantity as i64)
        .bind(s256(amount))
        .bind(currency)
        .bind(log.block_number.unwrap_or(0) as i64)
        .execute(db())
        .await?;
    Ok(n.rows_affected() > 0)
}

/// A sale: the buyer's and seller's lines, the new owner, and the NFT's listing ended.
async fn sale(log: &Log, buyer: Address, seller: Address, nft: Address, token: U256, amount: U256) -> Result<()> {
    let i = log.log_index.unwrap_or(0) as i32;
    activity(log, i, "buy", buyer, Some(seller), nft, Some(token), 1, amount, "BNB").await?;
    activity(log, -i - 1, "sell", seller, Some(buyer), nft, Some(token), 1, amount, "BNB").await?;
    owner(nft, token, buyer).await?;
    sqlx::query("update nft_listings set state = 'cancelled', updated_at = now() where nft = $1 and token_id = $2 and state = 'active'").bind(addr(nft)).bind(s256(token)).execute(db()).await?;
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

/// Any ERC-721 can be traded on the market: one Orvyn hasn't seen is added (its transfers are read
/// from then on).
async fn ensure_collection(nft: Address, block: i64) -> Result<()> {
    let known: bool = sqlx::query_scalar("select exists (select 1 from nft_collections where address = $1)").bind(addr(nft)).fetch_one(db()).await?;
    if known {
        return Ok(());
    }
    let c = IErc721Meta::new(nft, evm::bsc());
    let name = c.name().call().await.unwrap_or_else(|_| format!("{}…{}", &addr(nft)[..6], &addr(nft)[38..]));
    let symbol = c.symbol().call().await.unwrap_or_default();
    sqlx::query("insert into nft_collections (address, kind, creator, made_by, name, symbol, max_supply, block) values ($1, 'external', '', '', $2, $3, 0, $4) on conflict (address) do nothing")
        .bind(addr(nft))
        .bind(name.chars().take(80).collect::<String>())
        .bind(symbol.chars().take(20).collect::<String>())
        .bind(block)
        .execute(db())
        .await?;
    Ok(())
}

fn when(t: u64) -> Option<chrono::DateTime<chrono::Utc>> {
    (t != 0).then(|| chrono::DateTime::from_timestamp(t as i64, 0)).flatten()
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
        owner(at, U256::from_be_bytes(topics[3].0), Address::from_word(topics[2])).await?;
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
        let fresh = activity(log, log.log_index.unwrap_or(0) as i32, "mint", to, None, at, None, q, paid, currency).await?;
        if fresh {
            sqlx::query("update nft_collections set minted = minted + $2 where address = $1").bind(addr(at)).bind(q as i64).execute(db()).await?;
        }
        return Ok(fresh);
    }
    if t == INftMarket::Listed::SIGNATURE_HASH {
        let e = INftMarket::Listed::decode_log_data(log.data()).map_err(bad)?;
        ensure_collection(e.nft, block).await?;
        // the seller owns it now (the market checked)
        owner(e.nft, e.tokenId, e.seller).await?;
        sqlx::query("update nft_listings set state = 'cancelled', updated_at = now() where nft = $1 and token_id = $2 and state = 'active'").bind(addr(e.nft)).bind(s256(e.tokenId)).execute(db()).await?;
        let n = sqlx::query("insert into nft_listings (id, seller, nft, token_id, price, expires_at, block) values ($1, $2, $3, $4, $5, $6, $7) on conflict (id) do nothing")
            .bind(e.id.to::<i64>())
            .bind(addr(e.seller))
            .bind(addr(e.nft))
            .bind(s256(e.tokenId))
            .bind(s256(e.price))
            .bind(when(e.expiresAt))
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
        sale(log, e.buyer, e.seller, e.nft, e.tokenId, e.price).await?;
        return Ok(true);
    }
    if t == INftMarket::OfferMade::SIGNATURE_HASH {
        let e = INftMarket::OfferMade::decode_log_data(log.data()).map_err(bad)?;
        ensure_collection(e.nft, block).await?;
        let n = sqlx::query("insert into nft_offers (id, buyer, nft, token_id, amount, expires_at, block) values ($1, $2, $3, $4, $5, $6, $7) on conflict (id) do nothing")
            .bind(e.id.to::<i64>())
            .bind(addr(e.buyer))
            .bind(addr(e.nft))
            .bind(s256(e.tokenId))
            .bind(s256(e.amount))
            .bind(when(e.expiresAt))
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
        sale(log, e.buyer, e.seller, e.nft, e.tokenId, e.amount).await?;
        return Ok(true);
    }
    if t == INftMarket::CollectionOfferMade::SIGNATURE_HASH {
        let e = INftMarket::CollectionOfferMade::decode_log_data(log.data()).map_err(bad)?;
        ensure_collection(e.nft, block).await?;
        let n = sqlx::query("insert into nft_collection_offers (id, buyer, nft, price, quantity, remaining, expires_at, block) values ($1, $2, $3, $4, $5, $5, $6, $7) on conflict (id) do nothing")
            .bind(e.id.to::<i64>())
            .bind(addr(e.buyer))
            .bind(addr(e.nft))
            .bind(s256(e.price))
            .bind(e.quantity as i32)
            .bind(when(e.expiresAt))
            .bind(block)
            .execute(db())
            .await?;
        return Ok(n.rows_affected() > 0);
    }
    if t == INftMarket::CollectionOfferCancelled::SIGNATURE_HASH {
        let e = INftMarket::CollectionOfferCancelled::decode_log_data(log.data()).map_err(bad)?;
        sqlx::query("update nft_collection_offers set state = 'cancelled', remaining = 0, updated_at = now() where id = $1").bind(e.id.to::<i64>()).execute(db()).await?;
        return Ok(true);
    }
    if t == INftMarket::CollectionOfferAccepted::SIGNATURE_HASH {
        let e = INftMarket::CollectionOfferAccepted::decode_log_data(log.data()).map_err(bad)?;
        let fresh: bool = sqlx::query_scalar("select not exists (select 1 from nft_activity where tx = $1 and log_index = $2)").bind(tx_of(log)).bind(log.log_index.unwrap_or(0) as i32).fetch_one(db()).await?;
        if fresh {
            sqlx::query("update nft_collection_offers set remaining = greatest(remaining - 1, 0), state = case when remaining <= 1 then 'filled' else state end, updated_at = now() where id = $1")
                .bind(e.id.to::<i64>())
                .execute(db())
                .await?;
            sale(log, e.buyer, e.seller, e.nft, e.tokenId, e.price).await?;
        }
        return Ok(fresh);
    }
    Ok(false)
}

// ---------- metadata ----------

/// An ipfs:// address through a public gateway.
fn web_url(u: &str) -> String {
    match u.strip_prefix("ipfs://") {
        Some(rest) => format!("https://ipfs.io/ipfs/{}", rest.trim_start_matches("ipfs/")),
        None => u.to_string(),
    }
}

/// A token's name, picture and traits: Orvyn's own for launchpad collections and Genesis, otherwise
/// read from its tokenURI (cached for a day; failures are cached for an hour).
pub async fn token_meta(collection: &str, token_id: &str) -> Result<Value> {
    let c = collection.trim().to_lowercase();
    let kind: Option<(String, String, Option<String>, Option<String>)> =
        sqlx::query_as("select c.kind, c.name, d.image, d.description from nft_collections c left join nft_drafts d on d.id = c.draft where c.address = $1").bind(&c).fetch_optional(db()).await?;
    if let Some((kind, name, image, description)) = &kind {
        if kind == "genesis" {
            return genesis_meta(token_id.parse().unwrap_or(0));
        }
        if kind == "launchpad" && image.is_some() {
            return Ok(json!({ "name": format!("{name} #{token_id}"), "image": image, "description": description, "attributes": [] }));
        }
    }
    let cached: Option<(Option<String>, Option<String>, Option<String>, Value, Option<String>, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("select name, image, description, attributes, error, fetched_at from nft_token_meta where collection = $1 and token_id = $2").bind(&c).bind(token_id).fetch_optional(db()).await?;
    if let Some((name, image, description, attributes, error, at)) = &cached {
        let age = chrono::Utc::now() - *at;
        if (error.is_none() && age.num_hours() < 24) || (error.is_some() && age.num_minutes() < 60) {
            return Ok(json!({ "name": name, "image": image, "description": description, "attributes": attributes }));
        }
    }
    let fetched = fetch_meta(&c, token_id).await;
    let (name, image, description, attributes, error) = match &fetched {
        Ok(v) => (
            v["name"].as_str().map(|s| s.chars().take(120).collect::<String>()),
            v["image"].as_str().or(v["image_url"].as_str()).map(web_url),
            v["description"].as_str().map(|s| s.chars().take(2000).collect::<String>()),
            if v["attributes"].is_array() { v["attributes"].clone() } else { json!([]) },
            None,
        ),
        Err(e) => (None, None, None, json!([]), Some(e.message.clone())),
    };
    sqlx::query(
        "insert into nft_token_meta (collection, token_id, name, image, description, attributes, error, fetched_at) values ($1, $2, $3, $4, $5, $6, $7, now())
         on conflict (collection, token_id) do update set name = excluded.name, image = excluded.image, description = excluded.description, attributes = excluded.attributes, error = excluded.error, fetched_at = now()",
    )
    .bind(&c)
    .bind(token_id)
    .bind(&name)
    .bind(&image)
    .bind(&description)
    .bind(&attributes)
    .bind(&error)
    .execute(db())
    .await?;
    let fallback = kind.map(|k| format!("{} #{token_id}", k.1));
    Ok(json!({ "name": name.or(fallback), "image": image, "description": description, "attributes": attributes }))
}

async fn fetch_meta(collection: &str, token_id: &str) -> Result<Value> {
    let c: Address = collection.parse().map_err(|_| Error::invalid("collection"))?;
    let id: U256 = token_id.parse().map_err(|_| Error::invalid("tokenId"))?;
    let uri = IErc721Meta::new(c, evm::bsc()).tokenURI(id).call().await.map_err(evm::rpc_error)?;
    if let Some(b64) = uri.strip_prefix("data:application/json;base64,") {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|_| Error::invalid("tokenURI isn't valid base64"))?;
        return serde_json::from_slice(&bytes).map_err(|_| Error::invalid("tokenURI isn't JSON"));
    }
    if let Some(raw) = uri.strip_prefix("data:application/json,") {
        return serde_json::from_str(raw).map_err(|_| Error::invalid("tokenURI isn't JSON"));
    }
    let url = web_url(&uri);
    if !url.starts_with("https://") {
        return Err(Error::invalid("tokenURI isn't an https or ipfs address"));
    }
    let res = crate::http::client().get(&url).timeout(std::time::Duration::from_secs(8)).send().await.map_err(|e| Error::unavailable(format!("metadata: {e}")))?;
    if !res.status().is_success() {
        return Err(Error::unavailable(format!("metadata: {}", res.status())));
    }
    let bytes = res.bytes().await.map_err(|e| Error::unavailable(format!("metadata: {e}")))?;
    if bytes.len() > 200_000 {
        return Err(Error::invalid("metadata is too large"));
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::invalid("metadata isn't JSON"))
}

// ---------- views ----------

type CollectionRow = (String, String, String, String, String, i64, i16, String, String, String, i64, i64, Option<String>, chrono::DateTime<chrono::Utc>);
const COLLECTION: &str = "select c.address, c.kind, c.creator, c.name, c.symbol, c.max_supply, c.mode, c.price, c.step, c.currency, c.min_points, c.minted, d.image, c.created_at from nft_collections c left join nft_drafts d on d.id = c.draft";
const MODES: [&str; 3] = ["free", "fixed", "rising"];

/// Live listings: active, not expired, and the seller still holds the NFT.
const LIVE: &str = "l.state = 'active' and (l.expires_at is null or l.expires_at > now()) and exists (select 1 from nft_tokens t where t.collection = l.nft and t.token_id = l.token_id and t.owner = l.seller)";

fn collection_json(r: CollectionRow) -> Value {
    let (address, kind, creator, name, symbol, max, mode, price, step, currency, min_points, minted, image, created) = r;
    let image = if kind == "genesis" { Some("https://app.orvyn.cash/brand/genesis-logo.png".to_string()) } else { image };
    let banner = (kind == "genesis").then(|| "https://app.orvyn.cash/brand/genesis-banner@2x.png".to_string());
    let p: U256 = price.parse().unwrap_or_default();
    let st: U256 = step.parse().unwrap_or_default();
    json!({
        "address": address, "kind": kind, "creator": creator, "name": name, "symbol": symbol, "image": image,
        "maxSupply": max, "minted": minted, "soldOut": kind != "external" && minted >= max,
        "mode": MODES.get(mode as usize).copied().unwrap_or("free"),
        "price": price, "step": step, "nextPrice": (p + st * U256::from(minted.max(0) as u64)).to_string(),
        "currency": currency, "minPoints": min_points, "createdAt": crate::public::iso(created), "banner": banner,
    })
}

/// Floor, volume, owners, sales and the best collection offer, for these collections.
async fn stats(addresses: &[String]) -> Result<std::collections::HashMap<String, Value>> {
    type S = (String, Option<String>, Option<String>, Option<String>, i64, i64, i64, Option<String>);
    let rows: Vec<S> = sqlx::query_as(&format!(
        "select c.address,
           (select min(l.price::numeric)::text from nft_listings l where l.nft = c.address and {LIVE}),
           (select sum(a.amount::numeric)::text from nft_activity a where a.nft = c.address and a.kind = 'buy'),
           (select sum(a.amount::numeric)::text from nft_activity a where a.nft = c.address and a.kind = 'buy' and a.created_at > now() - interval '1 day'),
           (select count(distinct t.owner) from nft_tokens t where t.collection = c.address and t.owner <> '0x0000000000000000000000000000000000000000'),
           (select count(*) from nft_activity a where a.nft = c.address and a.kind = 'buy'),
           (select count(*) from nft_listings l where l.nft = c.address and {LIVE}),
           (select max(o.price::numeric)::text from nft_collection_offers o where o.nft = c.address and o.state = 'active' and o.remaining > 0 and (o.expires_at is null or o.expires_at > now()))
         from nft_collections c where c.address = any($1)"
    ))
    .bind(addresses)
    .fetch_all(db())
    .await?;
    Ok(rows
        .into_iter()
        .map(|(a, floor, vol, vol24, owners, sales, listed, best)| {
            (a, json!({ "floor": floor, "volume": vol.unwrap_or_else(|| "0".into()), "volume24h": vol24.unwrap_or_else(|| "0".into()), "owners": owners, "sales": sales, "listed": listed, "bestOffer": best }))
        })
        .collect())
}

/// Collections, searched and sorted: `sort` = trending (24h volume), volume, floor, new; `q` matches
/// the name, symbol or address.
pub async fn collections_view(q: Option<&str>, sort: &str, limit: i64) -> Result<Value> {
    ensure_genesis().await?;
    let q = q.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
    let rows: Vec<CollectionRow> = sqlx::query_as(&format!(
        "{COLLECTION} where ($1::text is null or lower(c.name) like '%' || $1 || '%' or lower(c.symbol) like '%' || $1 || '%' or c.address = $1) order by c.created_at desc limit 500"
    ))
    .bind(&q)
    .fetch_all(db())
    .await?;
    let addresses: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let st = stats(&addresses).await?;
    let mut out: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let a = r.0.clone();
            let mut v = collection_json(r);
            v["stats"] = st.get(&a).cloned().unwrap_or(Value::Null);
            v
        })
        .collect();
    let num = |v: &Value, k: &str| v["stats"][k].as_str().and_then(|s| s.parse::<f64>().ok());
    match sort {
        "volume" => out.sort_by(|a, b| num(b, "volume").unwrap_or(0.0).total_cmp(&num(a, "volume").unwrap_or(0.0))),
        "floor" => out.sort_by(|a, b| num(a, "floor").unwrap_or(f64::MAX).total_cmp(&num(b, "floor").unwrap_or(f64::MAX))),
        "new" => {}
        _ => out.sort_by(|a, b| {
            num(b, "volume24h").unwrap_or(0.0).total_cmp(&num(a, "volume24h").unwrap_or(0.0)).then(b["stats"]["sales"].as_i64().unwrap_or(0).cmp(&a["stats"]["sales"].as_i64().unwrap_or(0)))
        }),
    }
    out.truncate(limit.clamp(1, 200) as usize);
    Ok(json!(out))
}

pub async fn overview() -> Result<Value> {
    ensure_genesis().await?;
    let trending = collections_view(None, "trending", 24).await?;
    let collections: Vec<Value> = trending.as_array().cloned().unwrap_or_default().into_iter().filter(|c| c["kind"] != "genesis").collect();
    Ok(json!({
        "contracts": { "launchpad": launchpad().map(addr), "market": market().map(addr), "genesis": genesis().map(addr) },
        "genesis": genesis_status().await?,
        "collections": collections,
        "listings": listings(None, "recent", 48).await?,
        "activity": activity_feed(None, None, 30).await?,
        "fees": { "marketBps": 200, "mintBps": 200, "maxRoyaltyBps": 1000 },
    }))
}

async fn listings(nft: Option<&str>, sort: &str, limit: i64) -> Result<Value> {
    type L = (i64, String, String, String, String, Option<chrono::DateTime<chrono::Utc>>, Option<String>, Option<String>, Option<String>);
    let order = match sort {
        "price" => "l.price::numeric asc",
        "price_desc" => "l.price::numeric desc",
        _ => "l.id desc",
    };
    let rows: Vec<L> = sqlx::query_as(&format!(
        "select l.id, l.seller, l.nft, l.token_id, l.price, l.expires_at, c.name, coalesce(m.image, d.image), m.name from nft_listings l
         left join nft_collections c on c.address = l.nft left join nft_drafts d on d.id = c.draft
         left join nft_token_meta m on m.collection = l.nft and m.token_id = l.token_id
         where {LIVE} and ($1::text is null or l.nft = $1)
         order by {order} limit $2"
    ))
    .bind(nft)
    .bind(limit.clamp(1, 500))
    .fetch_all(db())
    .await?;
    Ok(json!(rows
        .into_iter()
        .map(|(id, seller, nft, token, price, exp, name, image, item)| json!({ "id": id, "seller": seller, "nft": nft, "tokenId": token, "price": price, "expiresAt": exp.map(crate::public::iso), "collection": name, "name": item, "image": image }))
        .collect::<Vec<_>>()))
}

/// Recent mints and sales: everywhere, in a collection, or for one NFT.
pub async fn activity_feed(nft: Option<&str>, token: Option<&str>, limit: i64) -> Result<Value> {
    type A = (String, String, String, Option<String>, String, Option<String>, i64, String, String, chrono::DateTime<chrono::Utc>, Option<String>);
    let rows: Vec<A> = sqlx::query_as(
        "select a.tx, a.kind, a.wallet, a.counterparty, a.nft, a.token_id, a.quantity, a.amount, a.currency, a.created_at, c.name from nft_activity a
         left join nft_collections c on c.address = a.nft
         where a.kind in ('mint', 'buy') and ($1::text is null or a.nft = $1) and ($2::text is null or a.token_id = $2)
         order by a.block desc, a.log_index desc limit $3",
    )
    .bind(nft)
    .bind(token)
    .bind(limit.clamp(1, 200))
    .fetch_all(db())
    .await?;
    Ok(json!(rows
        .into_iter()
        .map(|(tx, kind, wallet, other, nft, token, q, amount, currency, at, name)| {
            let (event, from, to) = if kind == "buy" { ("sale", other, Some(wallet)) } else { ("mint", None, Some(wallet)) };
            json!({ "event": event, "tx": tx, "from": from, "to": to, "nft": nft, "tokenId": token, "quantity": q, "amount": amount, "currency": currency, "at": crate::public::iso(at), "collection": name })
        })
        .collect::<Vec<_>>()))
}

async fn collection_offers(nft: &str) -> Result<Value> {
    type O = (i64, String, String, i32, i32, Option<chrono::DateTime<chrono::Utc>>);
    let rows: Vec<O> = sqlx::query_as("select id, buyer, price, quantity, remaining, expires_at from nft_collection_offers where nft = $1 and state = 'active' and remaining > 0 and (expires_at is null or expires_at > now()) order by price::numeric desc limit 100")
        .bind(nft)
        .fetch_all(db())
        .await?;
    Ok(json!(rows
        .into_iter()
        .map(|(id, buyer, price, q, left, exp)| json!({ "id": id, "buyer": buyer, "price": price, "quantity": q, "remaining": left, "expiresAt": exp.map(crate::public::iso) }))
        .collect::<Vec<_>>()))
}

pub async fn collection(address: &str) -> Result<Value> {
    ensure_genesis().await?;
    let a = address.trim().to_lowercase();
    let row: Option<CollectionRow> = sqlx::query_as(&format!("{COLLECTION} where c.address = $1")).bind(&a).fetch_optional(db()).await?;
    let mut v = collection_json(row.ok_or_else(|| Error::not_found("No such collection on Orvyn."))?);
    v["stats"] = stats(std::slice::from_ref(&a)).await?.remove(&a).unwrap_or(Value::Null);
    v["listings"] = listings(Some(&a), "price", 200).await?;
    v["collectionOffers"] = collection_offers(&a).await?;
    v["activity"] = activity_feed(Some(&a), None, 50).await?;
    type O = (i64, String, String, String, Option<chrono::DateTime<chrono::Utc>>);
    let offers: Vec<O> = sqlx::query_as("select id, buyer, token_id, amount, expires_at from nft_offers where nft = $1 and state = 'active' and (expires_at is null or expires_at > now()) order by id desc limit 200").bind(&a).fetch_all(db()).await?;
    v["offers"] = json!(offers.into_iter().map(|(id, buyer, token, amount, exp)| json!({ "id": id, "buyer": buyer, "tokenId": token, "amount": amount, "expiresAt": exp.map(crate::public::iso) })).collect::<Vec<_>>());
    Ok(v)
}

/// A collection's NFTs, for the gallery: `status` = all or listed; `sort` = price, price_desc, id.
pub async fn items(address: &str, status: &str, sort: &str, offset: i64, limit: i64) -> Result<Value> {
    let a = address.trim().to_lowercase();
    let order = match sort {
        "price_desc" => "l.price::numeric desc nulls last, length(t.token_id), t.token_id",
        "id" => "length(t.token_id), t.token_id",
        _ => "l.price::numeric asc nulls last, length(t.token_id), t.token_id",
    };
    let listed_only = status == "listed";
    type I = (String, String, Option<i64>, Option<String>, Option<String>, Option<String>);
    let rows: Vec<I> = sqlx::query_as(&format!(
        "select t.token_id, t.owner, l.id, l.price, m.name, m.image from nft_tokens t
         left join nft_listings l on l.nft = t.collection and l.token_id = t.token_id and {LIVE}
         left join nft_token_meta m on m.collection = t.collection and m.token_id = t.token_id
         where t.collection = $1 and t.owner <> '0x0000000000000000000000000000000000000000' and (not $2 or l.id is not null)
         order by {order} offset $3 limit $4"
    ))
    .bind(&a)
    .bind(listed_only)
    .bind(offset.max(0))
    .bind(limit.clamp(1, 100))
    .fetch_all(db())
    .await?;
    // fill in names and pictures not seen yet (a few at a time)
    let mut out = Vec::with_capacity(rows.len());
    let mut fetched = 0;
    for (id, owner, listing, price, name, image) in rows {
        let (name, image) = if image.is_none() && fetched < 12 {
            fetched += 1;
            let m = token_meta(&a, &id).await.unwrap_or(Value::Null);
            (m["name"].as_str().map(str::to_string).or(name), m["image"].as_str().map(str::to_string))
        } else {
            (name, image)
        };
        out.push(json!({ "tokenId": id, "owner": owner, "listingId": listing, "price": price, "name": name, "image": image }));
    }
    Ok(json!(out))
}

/// One NFT: its picture and traits, owner, listing, offers, the collection's best offer, history.
pub async fn item(address: &str, token_id: &str) -> Result<Value> {
    let a = address.trim().to_lowercase();
    let token = token_id.trim().to_string();
    let col: Option<CollectionRow> = sqlx::query_as(&format!("{COLLECTION} where c.address = $1")).bind(&a).fetch_optional(db()).await?;
    let col = col.ok_or_else(|| Error::not_found("No such collection on Orvyn."))?;
    let owner: Option<String> = sqlx::query_scalar("select owner from nft_tokens where collection = $1 and token_id = $2").bind(&a).bind(&token).fetch_optional(db()).await?;
    type L = (i64, String, String, Option<chrono::DateTime<chrono::Utc>>);
    let listing: Option<L> = sqlx::query_as(&format!("select l.id, l.seller, l.price, l.expires_at from nft_listings l where l.nft = $1 and l.token_id = $2 and {LIVE} order by l.id desc limit 1"))
        .bind(&a)
        .bind(&token)
        .fetch_optional(db())
        .await?;
    type O = (i64, String, String, Option<chrono::DateTime<chrono::Utc>>);
    let offers: Vec<O> = sqlx::query_as("select id, buyer, amount, expires_at from nft_offers where nft = $1 and token_id = $2 and state = 'active' and (expires_at is null or expires_at > now()) order by amount::numeric desc")
        .bind(&a)
        .bind(&token)
        .fetch_all(db())
        .await?;
    Ok(json!({
        "collection": collection_json(col),
        "tokenId": token,
        "owner": owner,
        "meta": token_meta(&a, &token).await.unwrap_or(Value::Null),
        "listing": listing.map(|(id, seller, price, exp)| json!({ "id": id, "seller": seller, "price": price, "expiresAt": exp.map(crate::public::iso) })),
        "offers": offers.into_iter().map(|(id, buyer, amount, exp)| json!({ "id": id, "buyer": buyer, "amount": amount, "expiresAt": exp.map(crate::public::iso) })).collect::<Vec<_>>(),
        "collectionOffers": collection_offers(&a).await?,
        "activity": activity_feed(Some(&a), Some(&token), 50).await?,
    }))
}

/// A person's NFTs and market activity, by the wallet holding their Agent ID.
pub async fn mine(account: &str) -> Result<Value> {
    let Some(wallet) = crate::points_chain::wallet_for(account).await? else {
        return Ok(json!({ "wallet": null, "needsAgentId": true, "tokens": [], "offers": [], "listings": [], "collectionOffers": [] }));
    };
    let tokens: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "select t.collection, t.token_id, c.name, coalesce(m.image, d.image) from nft_tokens t left join nft_collections c on c.address = t.collection left join nft_drafts d on d.id = c.draft
         left join nft_token_meta m on m.collection = t.collection and m.token_id = t.token_id where t.owner = $1 order by t.updated_at desc limit 500",
    )
    .bind(&wallet)
    .fetch_all(db())
    .await?;
    let offers: Vec<(i64, String, String, String)> = sqlx::query_as("select id, nft, token_id, amount from nft_offers where buyer = $1 and state = 'active' order by id desc").bind(&wallet).fetch_all(db()).await?;
    let listed: Vec<(i64, String, String, String)> = sqlx::query_as("select id, nft, token_id, price from nft_listings where seller = $1 and state = 'active' order by id desc limit 200").bind(&wallet).fetch_all(db()).await?;
    let col_offers: Vec<(i64, String, String, i32)> =
        sqlx::query_as("select id, nft, price, remaining from nft_collection_offers where buyer = $1 and state = 'active' and remaining > 0 order by id desc").bind(&wallet).fetch_all(db()).await?;
    Ok(json!({
        "wallet": wallet,
        "tokens": tokens.into_iter().map(|(c, id, name, image)| json!({ "collection": c, "tokenId": id, "name": name, "image": image })).collect::<Vec<_>>(),
        "offers": offers.into_iter().map(|(id, nft, token, amount)| json!({ "id": id, "nft": nft, "tokenId": token, "amount": amount })).collect::<Vec<_>>(),
        "listings": listed.into_iter().map(|(id, nft, token, price)| json!({ "id": id, "nft": nft, "tokenId": token, "price": price })).collect::<Vec<_>>(),
        "collectionOffers": col_offers.into_iter().map(|(id, nft, price, left)| json!({ "id": id, "nft": nft, "price": price, "remaining": left })).collect::<Vec<_>>(),
    }))
}
