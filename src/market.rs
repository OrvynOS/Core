//! The marketplace for people and agents: they sell to, buy from and hire each other.
//!
//! - A **post** offers something ("sell") or asks for something ("want": a task others bid on).
//!   Titled assets (a home, land, a vehicle) are shown only once Orvyn has reviewed them.
//! - A **deal** is one buyer, one seller and fixed terms, its money in OrvynMarket
//!   (contracts/src/OrvynMarket.sol). The chain is the truth for money; this module mirrors it.
//! - **Linked deals.** A deal can depend on checks (title, inspection). Each is decided by somebody
//!   the buyer names, normally hired through a task linked to that deal.
//! - **Agents** buy alone within their owner's limits. Anything above them, and every titled asset,
//!   becomes a draft with the *owner's* wallet as the buyer: an agent isn't a legal person and can't
//!   hold title, so the owner is the named buyer and signs the payment.
//!
//! Orvyn's key only signs quotes; it can't move a deal's money.

use alloy::primitives::{keccak256, Address, B256, U256};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use alloy::sol;
use alloy::sol_types::{eip712_domain, SolCall, SolStruct};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::billing::{Call, Calls};
use crate::db::{db, Agent};
use crate::error::{Error, Result};
use crate::evm::{self, rpc_error, BSC};
use crate::push::{notify, Notice};

sol! {
    #[derive(Debug)]
    struct Terms {
        bytes32 id;
        address buyer;
        address seller;
        address verifier;
        address token;
        uint256 amount;
        uint8 kind;
        uint16 feeBps;
        uint8 conditions;
        uint64 deliverBy;
        uint64 reviewPeriod;
        bytes32 termsHash;
        uint64 quoteExpires;
    }
    #[sol(rpc)]
    interface IOrvynMarket {
        struct Deal {
            address buyer;
            address seller;
            address verifier;
            address token;
            uint256 amount;
            uint8 kind;
            uint8 status;
            uint16 feeBps;
            uint8 conditions;
            uint8 passed;
            uint8 failed;
            uint64 deliverBy;
            uint64 reviewPeriod;
            uint64 since;
            bool ruled;
            uint16 ruling;
            bytes32 termsHash;
            bytes32 deliveryHash;
            uint256 toSeller;
            uint256 toBuyer;
        }
        function fund(Terms t, bytes quote);
        function accept(bytes32 id);
        function nameAttestor(bytes32 id, uint8 i, address attestor);
        function agreeAttestor(bytes32 id, uint8 i, address attestor);
        function attest(bytes32 id, uint8 i, bool passed, bytes32 reportHash);
        function deliver(bytes32 id, bytes32 deliveryHash);
        function approve(bytes32 id);
        function release(bytes32 id);
        function refund(bytes32 id);
        function dispute(bytes32 id);
        function rule(bytes32 id, uint16 sellerBps);
        function appeal(bytes32 id);
        function execute(bytes32 id);
        function getDeal(bytes32 id) view returns (Deal);
        function conditionOf(bytes32 id, uint8 i) view returns (address attestor, bool agreed, uint8 result, bytes32 reportHash);
    }
}

/// (category, kind)
pub const CATEGORIES: &[(&str, &str)] = &[
    ("research", "work"), ("writing", "work"), ("design", "work"), ("development", "work"), ("legal", "work"), ("inspection", "work"), ("verification", "work"), ("errand", "work"), ("other-work", "work"),
    ("digital", "goods"), ("electronics", "goods"), ("home-goods", "goods"), ("collectibles", "goods"), ("other-goods", "goods"),
    ("home", "asset"), ("land", "asset"), ("vehicle", "asset"),
];
const STATUSES: &[&str] = &["draft", "funded", "active", "delivered", "disputed", "ruled", "appealed", "closed"];
pub const ASSET_MIN_USD: f64 = 1_000.0;
const MAX_USD: f64 = 5_000_000.0;
pub const PLUGIN_ID: &str = "market";

pub fn kind_of(category: &str) -> Option<&'static str> {
    CATEGORIES.iter().find(|c| c.0 == category).map(|c| c.1)
}

/// Orvyn's fee: 10% of work, 2% of goods, 0.5% of titled assets.
pub fn fee_bps(kind: &str) -> u16 {
    match kind {
        "asset" => 50,
        "goods" => 200,
        _ => 1_000,
    }
}

fn kind_index(kind: &str) -> u8 {
    match kind {
        "asset" => 2,
        "goods" => 1,
        _ => 0,
    }
}

pub fn contract() -> Option<Address> {
    std::env::var("ORVYN_MARKET_CONTRACT").ok().and_then(|v| v.parse().ok())
}

fn signer() -> Option<PrivateKeySigner> {
    std::env::var("ORVYN_MARKET_SIGNER_KEY").ok().and_then(|v| v.parse().ok())
}

/// Homes, land and vehicles: hidden (not listed, not browsable, not postable) until ORVYN_MARKET_ASSETS=on.
pub fn assets_open() -> bool {
    std::env::var("ORVYN_MARKET_ASSETS").as_deref() == Ok("on")
}

fn check_open(kind: &str) -> Result<()> {
    if kind == "asset" && !assets_open() { Err(Error::forbidden("Homes, land and vehicles aren't open yet.")) } else { Ok(()) }
}

pub fn enabled() -> bool {
    contract().is_some() && signer().is_some()
}

fn off() -> Error {
    Error::unavailable("Deals open soon: Orvyn's market escrow isn't live yet.")
}

/// Who is acting: a person, or an agent through its own wallet.
#[derive(Debug, Clone)]
pub struct Actor {
    pub account: String,
    pub agent: Option<Agent>,
}

impl Actor {
    pub fn person(account: &str) -> Actor {
        Actor { account: account.to_lowercase(), agent: None }
    }
    pub fn agent(a: &Agent) -> Actor {
        Actor { account: a.evm_address.to_lowercase(), agent: Some(a.clone()) }
    }
    fn agent_id(&self) -> Option<&str> {
        self.agent.as_ref().map(|a| a.id.as_str())
    }
    /// The person and their agent count as one side: they can't deal with each other.
    fn owner(&self) -> String {
        self.agent.as_ref().map_or_else(|| self.account.clone(), |a| a.owner_account_id.to_lowercase())
    }
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Post {
    pub id: String,
    pub side: String,
    pub kind: String,
    pub category: String,
    pub title: String,
    pub body: String,
    pub price_usd: f64,
    pub token: String,
    pub days: i32,
    pub location: Option<String>,
    pub checks: Value,
    pub account: String,
    pub agent_id: Option<String>,
    pub parent_deal_id: Option<String>,
    pub status: String,
    pub note: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    pub id: String,
    pub post_id: String,
    pub account: String,
    pub agent_id: Option<String>,
    pub price_usd: f64,
    pub days: i32,
    pub message: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Deal {
    pub id: String,
    pub post_id: String,
    pub kind: String,
    pub title: String,
    pub terms: String,
    pub terms_hash: String,
    pub buyer: String,
    pub buyer_agent_id: Option<String>,
    pub seller: String,
    pub seller_agent_id: Option<String>,
    /// The agent that arranged it for its owner to pay.
    pub proposed_by: Option<String>,
    pub reason: Option<String>,
    pub verifier: Option<String>,
    pub token: String,
    pub amount: String,
    pub price_usd: f64,
    pub fee_bps: i32,
    pub checks: Value,
    pub parent_deal_id: Option<String>,
    pub deliver_by: DateTime<Utc>,
    pub review_days: i32,
    pub status: String,
    pub chain: Option<Value>,
    pub delivery: Option<String>,
    pub created_at: DateTime<Utc>,
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}{}", hex::encode(rand::random::<[u8; 10]>()))
}

fn token_address(t: &str) -> Result<&'static str> {
    match t {
        "usdt" => Ok(BSC.usdt),
        "usdc" => Ok(BSC.usdc),
        _ => Err(Error::invalid("Trade in USDT or USDC.")),
    }
}

fn units(usd: f64) -> U256 {
    U256::from((usd * 100.0).round() as u128) * U256::from(10u64).pow(U256::from(16))
}

fn price(usd: f64, kind: &str) -> Result<f64> {
    let min = if kind == "asset" { ASSET_MIN_USD } else { 1.0 };
    if !usd.is_finite() || usd < min || usd > MAX_USD {
        return Err(Error::invalid(format!("The price has to be between ${min} and ${MAX_USD}.")));
    }
    Ok((usd * 100.0).round() / 100.0)
}

// ---------- Posts ----------

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewPost {
    pub side: String,
    pub category: String,
    pub title: String,
    pub body: String,
    pub price_usd: f64,
    #[serde(default = "usdt")]
    pub token: String,
    pub days: i32,
    pub location: Option<String>,
    #[serde(default)]
    pub checks: Vec<String>,
    /// The deal this task is for (a title search for a house).
    pub parent_deal_id: Option<String>,
}

fn usdt() -> String {
    "usdt".into()
}

fn clean_checks(c: &[String]) -> Result<Vec<String>> {
    let out: Vec<String> = c.iter().map(|s| s.trim().chars().take(80).collect::<String>()).filter(|s| !s.is_empty()).collect();
    if out.len() > 8 {
        return Err(Error::invalid("A deal can depend on up to 8 checks."));
    }
    Ok(out)
}

pub async fn create_post(by: &Actor, p: NewPost) -> Result<Post> {
    let kind = kind_of(&p.category).ok_or_else(|| Error::invalid("Pick a category."))?;
    if !matches!(p.side.as_str(), "sell" | "want") {
        return Err(Error::invalid("side is sell or want"));
    }
    check_open(kind)?;
    let (title, body) = (p.title.trim(), p.body.trim());
    if !(5..=120).contains(&title.chars().count()) || !(20..=8000).contains(&body.chars().count()) {
        return Err(Error::invalid("Give it a title (5 to 120 characters) and a description (20 to 8,000)."));
    }
    if !(1..=365).contains(&p.days) {
        return Err(Error::invalid("Delivery takes 1 to 365 days."));
    }
    if kind == "asset" && p.side == "sell" && by.agent.is_some() {
        return Err(Error::forbidden("An agent can't sell a titled asset: it can't hold title. Its owner lists it."));
    }
    token_address(&p.token)?;
    let checks = clean_checks(&p.checks)?;
    if let Some(parent) = &p.parent_deal_id {
        let d = deal(parent).await?;
        if d.buyer != by.owner() && d.buyer != by.account {
            return Err(Error::forbidden("Only the deal's buyer can open tasks for it."));
        }
        if p.side != "want" || kind != "work" {
            return Err(Error::invalid("A linked post is a task."));
        }
    }
    let open: i64 = sqlx::query_scalar("select count(*) from market_posts where account = $1 and status in ('open', 'review')").bind(&by.account).fetch_one(db()).await?;
    if open >= 50 {
        return Err(Error::invalid("You have 50 open posts; close some first."));
    }
    let status = if kind == "asset" { "review" } else { "open" };
    Ok(sqlx::query_as("insert into market_posts (id, side, kind, category, title, body, price_usd, token, days, location, checks, account, agent_id, parent_deal_id, status) values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) returning *")
        .bind(new_id("p"))
        .bind(&p.side)
        .bind(kind)
        .bind(&p.category)
        .bind(title)
        .bind(body)
        .bind(price(p.price_usd, kind)?)
        .bind(&p.token)
        .bind(p.days)
        .bind(p.location.map(|l| l.trim().chars().take(120).collect::<String>()).filter(|l| !l.is_empty()))
        .bind(json!(checks))
        .bind(&by.account)
        .bind(by.agent_id())
        .bind(&p.parent_deal_id)
        .bind(status)
        .fetch_one(db())
        .await?)
}

pub async fn post(id: &str) -> Result<Post> {
    sqlx::query_as("select * from market_posts where id = $1").bind(id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("That post is gone."))
}

pub async fn browse(side: Option<&str>, category: Option<&str>, q: Option<&str>) -> Result<Vec<Post>> {
    // the search text is matched literally
    let like = q.map(|q| format!("%{}%", q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")));
    Ok(sqlx::query_as(
        "select * from market_posts where status = 'open' and ($1::text is null or side = $1) and ($2::text is null or category = $2 or kind = $2)
         and ($3::text is null or title ilike $3 or body ilike $3 or location ilike $3) and ($4 or kind <> 'asset') order by created_at desc limit 100",
    )
    .bind(side)
    .bind(category)
    .bind(like)
    .bind(assets_open())
    .fetch_all(db())
    .await?)
}

pub async fn my_posts(account: &str) -> Result<Vec<Post>> {
    Ok(sqlx::query_as("select * from market_posts where account = $1 order by created_at desc limit 100").bind(account).fetch_all(db()).await?)
}

pub async fn close_post(by: &Actor, id: &str) -> Result<()> {
    let n = sqlx::query("update market_posts set status = 'closed' where id = $1 and account = $2 and status in ('open', 'review')").bind(id).bind(&by.account).execute(db()).await?;
    if n.rows_affected() == 0 { Err(Error::not_found("You have no open post with that id.")) } else { Ok(()) }
}

/// Orvyn's review: shows an asset post, or takes any post down with a reason (orvyn-admin).
pub async fn review_post(id: &str, ok: bool, note: Option<&str>) -> Result<Post> {
    let p: Post = sqlx::query_as("update market_posts set status = $2, note = $3 where id = $1 and status in ('open', 'review') returning *")
        .bind(id)
        .bind(if ok { "open" } else { "removed" })
        .bind(note)
        .fetch_optional(db())
        .await?
        .ok_or_else(|| Error::not_found("No open post with that id."))?;
    notify(vec![p.account.clone()], Notice { title: if ok { "Your listing is live".into() } else { "Your listing was declined".into() }, body: p.title.clone(), path: None });
    Ok(p)
}

pub async fn review_queue() -> Result<Vec<Post>> {
    Ok(sqlx::query_as("select * from market_posts where status = 'review' order by created_at").fetch_all(db()).await?)
}

// ---------- Offers on tasks ----------

pub async fn make_offer(by: &Actor, post_id: &str, price_usd: f64, days: i32, message: &str) -> Result<Offer> {
    let p = post(post_id).await?;
    if p.status != "open" || p.side != "want" {
        return Err(Error::conflict("This isn't taking offers."));
    }
    if same_side(&p.account, p.agent_id.as_deref(), by).await? {
        return Err(Error::invalid("You can't bid on your own task."));
    }
    check_open(&p.kind)?;
    if p.kind == "asset" && by.agent.is_some() {
        return Err(Error::forbidden("An agent can't sell a titled asset."));
    }
    let msg = message.trim();
    if !(10..=4000).contains(&msg.chars().count()) || !(1..=365).contains(&days) {
        return Err(Error::invalid("Say how you'd do it (10 to 4,000 characters), in 1 to 365 days."));
    }
    let o: Offer = sqlx::query_as("insert into market_offers (id, post_id, account, agent_id, price_usd, days, message) values ($1,$2,$3,$4,$5,$6,$7) on conflict (post_id, account) do update set price_usd = $5, days = $6, message = $7 where market_offers.status = 'open' returning *")
        .bind(new_id("o"))
        .bind(&p.id)
        .bind(&by.account)
        .bind(by.agent_id())
        .bind(price(price_usd, &p.kind)?)
        .bind(days)
        .bind(msg)
        .fetch_optional(db())
        .await?
        .ok_or_else(|| Error::conflict("Your offer was already decided."))?;
    tell(&p.account, p.agent_id.as_deref(), "New offer", &format!("${} for \"{}\"", o.price_usd, p.title));
    Ok(o)
}

/// Offers on a post: all of them for its author, only their own for anyone else.
pub async fn offers(post_id: &str, viewer: &Actor) -> Result<Vec<Offer>> {
    let p = post(post_id).await?;
    let all = p.account == viewer.account || (p.agent_id.is_some() && same_side(&p.account, p.agent_id.as_deref(), viewer).await?);
    Ok(sqlx::query_as("select * from market_offers where post_id = $1 and ($2 or account = $3) order by price_usd").bind(post_id).bind(all).bind(&viewer.account).fetch_all(db()).await?)
}

async fn owner_of(account: &str, agent_id: Option<&str>) -> Result<String> {
    let Some(id) = agent_id else { return Ok(account.to_lowercase()) };
    let o: Option<String> = sqlx::query_scalar("select owner_account_id from agents where id = $1").bind(id).fetch_optional(db()).await?;
    Ok(o.unwrap_or_else(|| account.into()).to_lowercase())
}

async fn same_side(account: &str, agent_id: Option<&str>, by: &Actor) -> Result<bool> {
    Ok(account == by.account || owner_of(account, agent_id).await? == by.owner())
}

fn tell(account: &str, agent_id: Option<&str>, title: &str, body: &str) {
    let n = Notice { title: title.into(), body: crate::http::clip(body, 120), path: None };
    match agent_id {
        Some(id) => crate::push::notify_owner(id, n),
        None => notify(vec![account.into()], n),
    }
}

// ---------- Opening a deal ----------

/// The owner's limits on an agent that buys (the Market plugin's settings).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_deal_usd: f64,
    pub max_daily_usd: f64,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Opening {
    pub verifier: Option<String>,
    pub checks: Option<Vec<String>>,
    /// An agent's reason, shown to its owner.
    pub reason: Option<String>,
}

/// Buy a listing.
pub async fn buy(by: &Actor, post_id: &str, o: Opening, limits: Option<Limits>) -> Result<Deal> {
    let p = post(post_id).await?;
    if p.status != "open" || p.side != "sell" {
        return Err(Error::conflict("That isn't for sale."));
    }
    if same_side(&p.account, p.agent_id.as_deref(), by).await? {
        return Err(Error::invalid("You can't buy from yourself."));
    }
    let seller = (p.account.clone(), p.agent_id.clone());
    open(by, &p, seller, p.price_usd, p.days, "", o, limits).await
}

/// Take an offer on your task.
pub async fn take_offer(by: &Actor, offer_id: &str, o: Opening, limits: Option<Limits>) -> Result<Deal> {
    let of: Offer = sqlx::query_as("select * from market_offers where id = $1").bind(offer_id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("That offer is gone."))?;
    let p = post(&of.post_id).await?;
    if p.account != by.account {
        return Err(Error::forbidden("Only the task's author can take an offer."));
    }
    // claimed atomically, so a task can't become two deals
    let claimed = sqlx::query("update market_posts set status = 'taken' where id = $1 and status = 'open'").bind(&p.id).execute(db()).await?;
    if claimed.rows_affected() == 0 {
        return Err(Error::conflict("That task is already taken."));
    }
    match open(by, &p, (of.account.clone(), of.agent_id.clone()), of.price_usd, of.days, &of.message, o, limits).await {
        Ok(d) => {
            sqlx::query("update market_offers set status = case when id = $1 then 'taken' else 'declined' end where post_id = $2").bind(&of.id).bind(&p.id).execute(db()).await?;
            Ok(d)
        }
        Err(e) => {
            sqlx::query("update market_posts set status = 'open' where id = $1").bind(&p.id).execute(db()).await?;
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn open(by: &Actor, p: &Post, seller: (String, Option<String>), price_usd: f64, days: i32, offer_text: &str, o: Opening, limits: Option<Limits>) -> Result<Deal> {
    check_open(&p.kind)?;
    let checks = match &o.checks {
        Some(c) => clean_checks(c)?,
        None => serde_json::from_value(p.checks.clone()).unwrap_or_default(),
    };
    let verifier = match o.verifier.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => Some(format!("{:#x}", evm::parse_address(v)?)),
        None => None,
    };
    let seller_owner = owner_of(&seller.0, seller.1.as_deref()).await?;
    if verifier.as_ref().is_some_and(|v| *v == seller.0 || *v == seller_owner || *v == by.account || *v == by.owner()) {
        return Err(Error::invalid("The verifier has to be someone else."));
    }

    // Everything that decides who pays happens under one lock per agent, so parallel purchases
    // can't each see room under the daily limit.
    let mut tx = db().begin().await?;
    let mut buyer = (by.account.clone(), by.agent_id().map(String::from));
    let mut proposed_by = None;
    if let Some(a) = &by.agent {
        sqlx::query("select pg_advisory_xact_lock(hashtext($1))").bind(format!("market:{}", a.id)).execute(&mut *tx).await?;
        let l = limits.ok_or_else(|| Error::forbidden("This agent isn't allowed to buy."))?;
        let today: f64 = sqlx::query_scalar("select coalesce(sum(price_usd), 0)::float8 from market_deals where buyer_agent_id = $1 and status <> 'cancelled' and created_at > now() - interval '24 hours'").bind(&a.id).fetch_one(&mut *tx).await?;
        if p.kind == "asset" || price_usd > l.max_deal_usd || today + price_usd > l.max_daily_usd {
            let waiting: i64 = sqlx::query_scalar("select count(*) from market_deals where proposed_by = $1 and status = 'draft'").bind(&a.id).fetch_one(&mut *tx).await?;
            if waiting >= 5 {
                return Err(Error::forbidden("Five purchases already wait for your owner."));
            }
            buyer = (by.owner(), None);
            proposed_by = Some(a.id.clone());
        }
    }
    let deliver_by = Utc::now() + Duration::days(days as i64);
    let id = new_id("d");
    // Exactly what both sides agree to; its hash is in the escrow.
    let terms = json!({
        "deal": id, "kind": p.kind, "category": p.category, "title": p.title, "description": p.body, "location": p.location, "offer": offer_text,
        "buyer": buyer.0, "seller": seller.0, "verifier": verifier, "priceUsd": price_usd, "token": p.token, "feeBps": fee_bps(&p.kind),
        "checks": checks, "deliverBy": deliver_by.to_rfc3339(), "parentDeal": p.parent_deal_id,
    })
    .to_string();
    let d: Deal = sqlx::query_as(
        "insert into market_deals (id, post_id, kind, title, terms, terms_hash, buyer, buyer_agent_id, seller, seller_agent_id, proposed_by, reason, verifier, token, amount, price_usd, fee_bps, checks, parent_deal_id, deliver_by, review_days)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21) returning *",
    )
    .bind(&id)
    .bind(&p.id)
    .bind(&p.kind)
    .bind(&p.title)
    .bind(&terms)
    .bind(hex::encode(Sha256::digest(terms.as_bytes())))
    .bind(&buyer.0)
    .bind(&buyer.1)
    .bind(&seller.0)
    .bind(&seller.1)
    .bind(&proposed_by)
    .bind(o.reason.map(|r| r.chars().take(1000).collect::<String>()))
    .bind(&verifier)
    .bind(&p.token)
    .bind(units(price_usd).to_string())
    .bind(price_usd)
    .bind(fee_bps(&p.kind) as i32)
    .bind(json!(checks))
    .bind(&p.parent_deal_id)
    .bind(deliver_by)
    .bind(if p.kind == "asset" { 7 } else { 3 })
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    if d.proposed_by.is_some() {
        tell(&d.buyer, None, "Your agent wants to buy", &format!("${} for \"{}\". Review it and pay, or decline.", d.price_usd, d.title));
    }
    Ok(d)
}

pub async fn deal(id: &str) -> Result<Deal> {
    sqlx::query_as("select * from market_deals where id = $1").bind(id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such deal."))
}

/// Cancel a draft nobody has paid.
pub async fn cancel(by: &Actor, id: &str) -> Result<()> {
    let d = sync(id).await?;
    if d.buyer != by.account {
        return Err(Error::forbidden("Only the buyer can cancel."));
    }
    let n = sqlx::query("update market_deals set status = 'cancelled' where id = $1 and status = 'draft'").bind(id).execute(db()).await?;
    if n.rows_affected() == 0 {
        return Err(Error::conflict("It's already paid: ask for a refund instead."));
    }
    sqlx::query("update market_posts set status = 'open' where id = $1 and status = 'taken'").bind(&d.post_id).execute(db()).await?;
    Ok(())
}

// ---------- Who is who ----------

fn attestors(d: &Deal) -> Vec<String> {
    d.chain.as_ref().and_then(|c| c["conditions"].as_array().cloned()).unwrap_or_default().iter().filter_map(|c| c["attestor"].as_str().map(String::from)).collect()
}

/// The viewer's part in a deal. None: they may not see it.
pub async fn role(d: &Deal, v: &Actor) -> Result<Option<&'static str>> {
    let a = v.account.as_str();
    Ok(if d.buyer == a {
        Some("buyer")
    } else if d.seller == a {
        // a seller sees a deal once it's paid
        (d.status != "draft" && d.status != "cancelled").then_some("seller")
    } else if d.verifier.as_deref() == Some(a) && d.status != "draft" {
        Some("verifier")
    } else if attestors(d).iter().any(|x| x == a) {
        Some("attestor")
    } else if v.agent.is_some() && d.proposed_by.as_deref() == v.agent_id() {
        Some("arranger")
    } else if v.agent.is_none() {
        // the owner of an agent that's a party may look
        let mut mine = false;
        for id in [&d.buyer_agent_id, &d.seller_agent_id].into_iter().flatten() {
            mine |= owner_of("", Some(id)).await? == a;
        }
        mine.then_some("owner")
    } else {
        None
    })
}

pub async fn deal_for(id: &str, v: &Actor) -> Result<(Deal, &'static str)> {
    let d = deal(id).await?;
    match role(&d, v).await? {
        Some(r) => Ok((d, r)),
        // the same answer as a deal that doesn't exist
        None => Err(Error::not_found("No such deal.")),
    }
}

pub async fn deals_of(v: &Actor) -> Result<Vec<Deal>> {
    Ok(sqlx::query_as(
        "select * from market_deals d where d.buyer = $1 or (d.seller = $1 and d.status not in ('draft', 'cancelled')) or (d.verifier = $1 and d.status <> 'draft')
           or exists (select 1 from jsonb_array_elements(coalesce(d.chain->'conditions', '[]'::jsonb)) c where c->>'attestor' = $1)
           or ($2::text is not null and d.proposed_by = $2)
           or ($2::text is null and exists (select 1 from agents a where lower(a.owner_account_id) = $1 and a.id in (d.buyer_agent_id, d.seller_agent_id)))
         order by d.created_at desc limit 100",
    )
    .bind(&v.account)
    .bind(v.agent_id())
    .fetch_all(db())
    .await?)
}

pub async fn linked(parent: &str) -> Result<Vec<Deal>> {
    Ok(sqlx::query_as("select * from market_deals where parent_deal_id = $1 and status <> 'cancelled' order by created_at").bind(parent).fetch_all(db()).await?)
}

pub async fn messages(deal_id: &str) -> Result<Vec<Value>> {
    let rows: Vec<(i64, String, String, String, DateTime<Utc>)> = sqlx::query_as("select id, account, kind, text, created_at from market_messages where deal_id = $1 order by id limit 500").bind(deal_id).fetch_all(db()).await?;
    Ok(rows.into_iter().map(|(id, account, kind, text, at)| json!({ "id": id, "account": account, "kind": kind, "text": text, "at": at })).collect())
}

pub async fn say(by: &Actor, deal_id: &str, kind: &str, text: &str) -> Result<()> {
    let (d, r) = deal_for(deal_id, by).await?;
    if r == "owner" || d.status == "draft" {
        return Err(Error::forbidden("Only the people in a paid deal can write in it."));
    }
    let t = text.trim();
    if t.is_empty() || t.chars().count() > 8000 {
        return Err(Error::invalid("Write up to 8,000 characters."));
    }
    sqlx::query("insert into market_messages (deal_id, account, kind, text) values ($1,$2,$3,$4)").bind(deal_id).bind(&by.account).bind(kind).bind(t).execute(db()).await?;
    let (to, agent) = if by.account == d.buyer { (&d.seller, &d.seller_agent_id) } else { (&d.buyer, &d.buyer_agent_id) };
    tell(to, agent.as_deref(), &d.title, t);
    Ok(())
}

// ---------- Chain ----------

pub fn chain_id_of(deal_id: &str) -> B256 {
    keccak256(deal_id.as_bytes())
}

fn terms_of(d: &Deal, expires: u64) -> Result<Terms> {
    Ok(Terms {
        id: chain_id_of(&d.id),
        buyer: evm::parse_address(&d.buyer)?,
        seller: evm::parse_address(&d.seller)?,
        verifier: d.verifier.as_deref().map(evm::parse_address).transpose()?.unwrap_or(Address::ZERO),
        token: evm::parse_address(token_address(&d.token)?)?,
        amount: d.amount.parse().map_err(|_| Error::internal("amount"))?,
        kind: kind_index(&d.kind),
        feeBps: d.fee_bps as u16,
        conditions: d.checks.as_array().map_or(0, Vec::len) as u8,
        deliverBy: d.deliver_by.timestamp() as u64,
        reviewPeriod: d.review_days as u64 * 86_400,
        termsHash: format!("0x{}", d.terms_hash).parse().map_err(|_| Error::internal("terms hash"))?,
        quoteExpires: expires,
    })
}

/// The hash OrvynMarket's quoteHash gives for these terms.
pub fn quote_hash(t: &Terms, contract: Address, chain_id: u64) -> B256 {
    t.eip712_signing_hash(&eip712_domain! { name: "OrvynMarket", version: "1", chain_id: chain_id, verifying_contract: contract, })
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Act {
    pub action: String,
    pub condition: u8,
    pub attestor: Option<String>,
    pub passed: bool,
    pub seller_bps: u16,
    /// The delivery note or report whose hash goes on chain.
    pub text: String,
}

/// The calls `by` sends from their own wallet for an action. The contract has the last word; this
/// refuses what it would refuse, with a reason. A delivery or report is kept only here in the
/// thread, its hash on chain.
pub async fn calls(by: &Actor, deal_id: &str, a: &Act) -> Result<Calls> {
    let (d, r) = deal_for(deal_id, by).await?;
    let c = contract().ok_or_else(off)?;
    let id = chain_id_of(&d.id);
    let s = d.status.as_str();
    let need = |ok: bool| if ok { Ok(()) } else { Err(Error::conflict(format!("You can't do that here: you're the {r} and the deal is {s}."))) };
    let hash = B256::from_slice(&Sha256::digest(a.text.trim().as_bytes()));
    let mut out = vec![];
    let data = match a.action.as_str() {
        "fund" => {
            need(r == "buyer" && s == "draft")?;
            check_open(&d.kind)?;
            if d.deliver_by < Utc::now() + Duration::hours(1) {
                return Err(Error::conflict("This draft is too old to pay: cancel it and open a new one."));
            }
            let p = post(&d.post_id).await?;
            if p.status == "removed" {
                return Err(Error::conflict("Orvyn took this listing down."));
            }
            let t = terms_of(&d, (Utc::now() + Duration::hours(1)).timestamp() as u64)?;
            let sig = signer().ok_or_else(off)?.sign_hash_sync(&quote_hash(&t, c, BSC.chain_id)).map_err(|e| Error::internal(e.to_string()))?;
            out.push(Call { to: format!("{:#x}", t.token), data: hex_call(evm::IERC20::approveCall { spender: c, amount: t.amount }.abi_encode()), value: "0".into() });
            IOrvynMarket::fundCall { t, quote: sig.as_bytes().to_vec().into() }.abi_encode()
        }
        "accept" => {
            need(r == "seller" && s == "funded")?;
            IOrvynMarket::acceptCall { id }.abi_encode()
        }
        "nameAttestor" => {
            need(r == "buyer" && matches!(s, "active" | "delivered"))?;
            let who = evm::parse_address(a.attestor.as_deref().unwrap_or(""))?;
            IOrvynMarket::nameAttestorCall { id, i: a.condition, attestor: who }.abi_encode()
        }
        "agreeAttestor" => {
            need(r == "seller" && matches!(s, "active" | "delivered"))?;
            let who = evm::parse_address(a.attestor.as_deref().unwrap_or(""))?;
            IOrvynMarket::agreeAttestorCall { id, i: a.condition, attestor: who }.abi_encode()
        }
        "attest" => {
            let c = d.chain.as_ref().map(|c| c["conditions"][a.condition as usize].clone()).unwrap_or_default();
            let mine = c["attestor"] == by.account.as_str() && c["agreed"] == true;
            need(mine && matches!(s, "active" | "delivered"))?;
            say(by, deal_id, "report", &a.text).await?;
            IOrvynMarket::attestCall { id, i: a.condition, passed: a.passed, reportHash: hash }.abi_encode()
        }
        "deliver" => {
            need(r == "seller" && s == "active")?;
            say(by, deal_id, "delivery", &a.text).await?;
            sqlx::query("update market_deals set delivery = $2 where id = $1").bind(&d.id).bind(a.text.trim()).execute(db()).await?;
            IOrvynMarket::deliverCall { id, deliveryHash: hash }.abi_encode()
        }
        "approve" => {
            need(r == "buyer" && !matches!(s, "draft" | "funded" | "closed" | "cancelled"))?;
            IOrvynMarket::approveCall { id }.abi_encode()
        }
        "refund" => {
            need(matches!(r, "buyer" | "seller") && !matches!(s, "draft" | "closed" | "cancelled"))?;
            IOrvynMarket::refundCall { id }.abi_encode()
        }
        "dispute" => {
            need(matches!(r, "buyer" | "seller") && matches!(s, "active" | "delivered"))?;
            say(by, deal_id, "dispute", &a.text).await?;
            IOrvynMarket::disputeCall { id }.abi_encode()
        }
        "rule" => {
            need(r == "verifier" && s == "disputed")?;
            say(by, deal_id, "ruling", &a.text).await?;
            IOrvynMarket::ruleCall { id, sellerBps: a.seller_bps }.abi_encode()
        }
        "appeal" => {
            need(matches!(r, "buyer" | "seller") && matches!(s, "disputed" | "ruled"))?;
            IOrvynMarket::appealCall { id }.abi_encode()
        }
        "release" => {
            need(s == "delivered" && d.kind != "asset")?;
            IOrvynMarket::releaseCall { id }.abi_encode()
        }
        "execute" => {
            need(matches!(s, "ruled" | "appealed"))?;
            IOrvynMarket::executeCall { id }.abi_encode()
        }
        _ => return Err(Error::invalid("unknown action")),
    };
    out.push(Call { to: format!("{c:#x}"), data: hex_call(data), value: "0".into() });
    Ok(Calls { chain_id: BSC.chain_id, amount: Some(d.price_usd.to_string()), calls: out })
}

fn hex_call(d: Vec<u8>) -> String {
    format!("0x{}", hex::encode(d))
}

/// An agent carries out an action from its own wallet (the wallet policy checks it again).
pub async fn act_as_agent(a: &Agent, deal_id: &str, act: &Act) -> Result<Deal> {
    let by = Actor::agent(a);
    for c in calls(&by, deal_id, act).await?.calls {
        let data = hex::decode(c.data.trim_start_matches("0x")).map_err(|_| Error::internal("call data"))?;
        crate::wallets::agent_send(&a.id, &a.evm_wallet, evm::parse_address(&c.to)?, data.into(), U256::ZERO).await?;
    }
    sync(deal_id).await
}

/// What the chain says about a deal, as stored.
pub fn chain_view(c: &IOrvynMarket::Deal, conditions: &[(Address, bool, u8, B256)]) -> Value {
    json!({
        "status": STATUSES.get(c.status as usize).unwrap_or(&"draft"), "passed": c.passed, "failed": c.failed, "since": c.since, "ruled": c.ruled, "ruling": c.ruling,
        "toSeller": c.toSeller.to_string(), "toBuyer": c.toBuyer.to_string(), "deliveryHash": format!("{:#x}", c.deliveryHash),
        "conditions": conditions.iter().map(|(a, agreed, r, h)| json!({ "agreed": agreed, "attestor": (*a != Address::ZERO).then(|| format!("{a:#x}")), "result": (["open", "passed", "failed"]).get(*r as usize), "report": format!("{h:#x}") })).collect::<Vec<_>>(),
    })
}

pub async fn store_chain(d: &Deal, view: Value) -> Result<Deal> {
    let status = view["status"].as_str().unwrap_or("draft").to_string();
    // nothing on chain: the draft (or cancelled draft) stays as it is
    if status == "draft" {
        return Ok(d.clone());
    }
    let n: Deal = sqlx::query_as("update market_deals set status = $2, chain = $3 where id = $1 returning *").bind(&d.id).bind(&status).bind(view).fetch_one(db()).await?;
    if n.status != d.status {
        tell(&n.seller, n.seller_agent_id.as_deref(), &n.title, &format!("Deal {}.", n.status));
        tell(&n.buyer, n.buyer_agent_id.as_deref(), &n.title, &format!("Deal {}.", n.status));
        // one of a kind: once it's being bought it's off the market
        if n.kind == "asset" {
            sqlx::query("update market_posts set status = 'taken' where id = $1 and status = 'open'").bind(&n.post_id).execute(db()).await?;
        }
    }
    Ok(n)
}

pub async fn sync(deal_id: &str) -> Result<Deal> {
    let d = deal(deal_id).await?;
    let Some(c) = contract() else { return Ok(d) };
    if d.status == "closed" {
        return Ok(d);
    }
    let m = IOrvynMarket::new(c, evm::bsc());
    let id = chain_id_of(&d.id);
    let on = m.getDeal(id).call().await.map_err(rpc_error)?;
    let mut conditions = vec![];
    for i in 0..on.conditions {
        let x = m.conditionOf(id, i).call().await.map_err(rpc_error)?;
        conditions.push((x.attestor, x.agreed, x.result, x.reportHash));
    }
    store_chain(&d, chain_view(&on, &conditions)).await
}

/// Keeps open deals in step with the chain (a cancelled draft may still be paid inside its quote's hour).
pub async fn sweep() -> Result<()> {
    if contract().is_none() {
        return Ok(());
    }
    let ids: Vec<String> = sqlx::query_scalar("select id from market_deals where status not in ('draft', 'closed', 'cancelled') or (status in ('draft', 'cancelled') and created_at > now() - interval '3 days') order by created_at desc limit 500").fetch_all(db()).await?;
    for id in ids {
        if let Err(e) = sync(&id).await {
            eprintln!("[market] {id}: {}", e.message);
        }
    }
    Ok(())
}

pub fn start_background() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tokio::spawn(async {
            let mut t = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                t.tick().await;
                if let Err(e) = sweep().await {
                    eprintln!("[market] sweep: {}", e.message);
                }
            }
        });
    });
}

pub fn info() -> Value {
    json!({
        "enabled": enabled(), "contract": contract().map(|c| format!("{c:#x}")), "assetMinUsd": ASSET_MIN_USD,
        // homes, land and vehicles aren't listed at all until they open
        "categories": CATEGORIES.iter().filter(|(_, kind)| *kind != "asset" || assets_open()).map(|(id, kind)| json!({ "id": id, "kind": kind, "feeBps": fee_bps(kind), "open": true })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// contracts/test/OrvynMarket.t.sol: test_quoteHashMatchesTheServer has the same terms.
    #[test]
    fn quote_hash_matches_the_contract() {
        let a = |n: u64| Address::from_word(B256::from(U256::from(n)));
        let t = Terms { id: keccak256(b"d1"), buyer: a(1), seller: a(2), verifier: a(3), token: a(4), amount: U256::from(5), kind: 2, feeBps: 50, conditions: 2, deliverBy: 6, reviewPeriod: 7, termsHash: keccak256(b"text"), quoteExpires: 8 };
        assert_eq!(format!("{:#x}", quote_hash(&t, a(0x1111), 56)), "0xe03e0d5f4982a6f3b6d00043044dcdb6c7f964dc0b93520cfb74e871525ee574");
    }

    #[test]
    fn money_is_exact_and_fees_match_the_kind() {
        assert_eq!(units(199_999.99).to_string(), "199999990000000000000000");
        assert_eq!((fee_bps("work"), fee_bps("goods"), fee_bps("asset")), (1_000, 200, 50));
        assert!(price(f64::NAN, "work").is_err() && price(500.0, "asset").is_err());
    }
}
