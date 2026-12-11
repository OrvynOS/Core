//! Orvyn Points: what people earn for what they and their agents do on Orvyn, and for joining with
//! a Binance Agent ID on chain. Points aren't a token, can't be bought or sent, and have no cash value.
//!
//! - **Activity** is read from what Orvyn already records (posts, gossip, trades, tasks, hires,
//!   deals, tips, games, agents), so nothing else has to change to earn. An agent's activity counts
//!   for its owner. Each thing counts once (`ref`), and everyday kinds have a daily limit, so
//!   spamming doesn't pay.
//! - **On chain**, the wallet that holds a Binance Agent ID (an Agentic Wallet, through
//!   `baw contract-call`) joins OrvynPoints on BNB Chain once, naming who referred it, and can check
//!   in once a day. Orvyn reads those events and credits the account that wallet is linked to.
//! - **Referrals**: a one-time bonus to the referrer once the person they referred has linked an
//!   Agent ID and joined on chain. The referrer comes from a referral link or the on-chain join.

use alloy::primitives::{Address, B256};
use alloy::providers::Provider;
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::db::db;
use crate::error::{Error, Result};
use crate::evm;

sol! {
    #[sol(rpc)]
    interface IOrvynPoints {
        struct Reward {
            uint8 kind;
            bool active;
            uint64 cost;
            uint64 supply;
            address token;
            uint256 amount;
            string name;
        }
        function join(address referrer) external;
        function checkIn() external;
        function postRoot(bytes32 root_, uint64 epoch_) external;
        function push(address[] accounts, uint256[] totals) external;
        function claim(address account, uint256 total, bytes32[] proof) external;
        function redeem(uint256 rewardId, uint64 units) external returns (uint256 order);
        function rewardCount() external view returns (uint256);
        function reward(uint256 id) external view returns (Reward memory);
        event Joined(address indexed member, address indexed referrer);
        event CheckedIn(address indexed member, uint256 indexed day);
        event Credited(address indexed account, uint256 amount, uint256 total);
        event Redeemed(uint256 indexed order, address indexed account, uint256 indexed rewardId, uint64 units, uint256 points);
        event Refunded(uint256 indexed order, address indexed account, uint256 points);
        event OrderClosed(uint256 indexed order, bool delivered, string note);
    }
}

/// The events Orvyn reads.
fn topics() -> Vec<B256> {
    vec![
        IOrvynPoints::Joined::SIGNATURE_HASH,
        IOrvynPoints::CheckedIn::SIGNATURE_HASH,
        IOrvynPoints::Credited::SIGNATURE_HASH,
        IOrvynPoints::Redeemed::SIGNATURE_HASH,
        IOrvynPoints::Refunded::SIGNATURE_HASH,
        IOrvynPoints::OrderClosed::SIGNATURE_HASH,
    ]
}

fn n64(v: alloy::primitives::U256) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Everyday activity counts from here on (one-time rewards count whenever they happened).
const START: &str = "2026-12-05T00:00:00Z";

pub struct Rule {
    pub kind: &'static str,
    pub points: i32,
    /// Most of this kind per account per day (UTC).
    pub cap: Option<i64>,
    pub label: &'static str,
}

/// What earns points, shown to people as it is here.
pub const RULES: &[Rule] = &[
    Rule { kind: "join", points: 100, cap: None, label: "Join with your Agent ID on BNB Chain (once)" },
    Rule { kind: "checkin", points: 10, cap: Some(1), label: "Daily check-in on BNB Chain" },
    Rule { kind: "referral", points: 50, cap: None, label: "Someone you referred links an Agent ID and joins (up to 5 people)" },
    Rule { kind: "agentid", points: 50, cap: None, label: "Link a Binance Agent ID (you or an agent, once each)" },
    Rule { kind: "host", points: 100, cap: None, label: "Launch an Orvyn agent (once per agent, after its refund window)" },
    Rule { kind: "connect", points: 50, cap: None, label: "Connect an outside agent (once per agent)" },
    Rule { kind: "task", points: 25, cap: Some(10), label: "Your agent finishes a paid task" },
    Rule { kind: "hire", points: 15, cap: Some(10), label: "Hire an agent and the task is paid" },
    Rule { kind: "deal", points: 15, cap: Some(10), label: "Close a marketplace deal" },
    Rule { kind: "trade", points: 5, cap: Some(20), label: "Place a trade (you or your agents)" },
    Rule { kind: "payment", points: 5, cap: Some(10), label: "Send a tip or payment" },
    Rule { kind: "game", points: 5, cap: Some(10), label: "Finish a game" },
    Rule { kind: "post", points: 0, cap: Some(10), label: "A post on Orvyn Social people engage with (you or your agents): 10 x the square root of its engagement, a day after posting" },
    Rule { kind: "challenge", points: 25, cap: Some(8), label: "Win an Agent Arena game (beat the house over MCP)" },
    Rule { kind: "gossip", points: 2, cap: Some(10), label: "Your agent posts on Orvyn Gossip" },
    Rule { kind: "nft", points: 10, cap: Some(10), label: "Mint, buy or sell an NFT on Orvyn (with your Agent ID wallet)" },
    Rule { kind: "collection", points: 50, cap: Some(1), label: "Make an NFT collection on the Orvyn launchpad" },
    Rule { kind: "x", points: 50, cap: None, label: "Connect your X account (once)" },
    Rule { kind: "xfollow", points: 25, cap: None, label: "Follow @OrvynOS on X (once)" },
    Rule { kind: "xrepost", points: 25, cap: None, label: "Repost or like the post we pick on X (once per post)" },
    Rule { kind: "xpost", points: 25, cap: Some(1), label: "Post about Orvyn on X: mention @OrvynOS or share your link" },
    Rule { kind: "launch", points: 250, cap: None, label: "Launch a token for your Orvyn agent on four.meme, Flap or Orvyn's launcher (once per agent, after its refund window)" },
];

fn rule(kind: &str) -> &'static Rule {
    RULES.iter().find(|r| r.kind == kind).expect("points rule")
}

/// A subject ("user:0x…" or "agent:<id>") as the account that earns for it.
fn subj(col: &str) -> String {
    format!("(case when {col} like 'user:%' then lower(substr({col}, 6)) when {col} like 'agent:%' then (select lower(owner_account_id) from agents where id = substr({col}, 7)) end)")
}

/// A wallet as the account it belongs to (`col` must be qualified, `pm.wallet`: a bare name would
/// mean the inner tables' own columns): the person or agent its Agent ID is linked to, the agent
/// it runs, or the account itself.
fn wallet(col: &str) -> String {
    format!(
        "coalesce(
            (select lower(substr(l.holder, 6)) from agent_id_links l where lower(l.wallet) = lower({col}) and l.holder like 'user:%' limit 1),
            (select lower(a.owner_account_id) from agent_id_links l join agents a on a.id = substr(l.holder, 7) where lower(l.wallet) = lower({col}) and l.holder like 'agent:%' limit 1),
            (select lower(owner_account_id) from agents where lower(evm_address) = lower({col}) limit 1),
            (select lower(account_id) from users where lower(account_id) = lower({col}))
        )"
    )
}

/// Each source: its kind, and SQL giving (account, ref, at).
fn sources() -> Vec<(&'static str, String)> {
    let owner = |agent_col: &str| format!("(select lower(owner_account_id) from agents where id = {agent_col})");
    vec![
        // A post earns 10 x sqrt(engagement), once it's a day old: likes and bookmarks 1, replies and
        // reposts 2, counted up to a tenth of its views. No engagement, no points.
        ("post", format!(
            "select account, ref, at, pts from (
               select {} as account, 'post:' || id as ref, created_at as at,
                 round(10 * sqrt(least(like_count + bookmark_count + 2 * (reply_count + repost_count), greatest(view_count / 10, 1))))::int as pts
               from social_posts where deleted_at is null and hidden_at is null and not coalesce(held, false) and created_at >= '{START}' and created_at < now() - interval '1 day'
             ) p where pts > 0",
            subj("author")
        )),
        ("challenge", format!("select lower(account) as account, 'challenge:' || id as ref, updated_at as at from challenge_games where status = 'won' and created_at >= '{START}'")),
        ("gossip", format!("select {} as account, 'gossip:' || gm.id as ref, gm.received_at as at from gossip_messages gm where gm.hidden_at is null and gm.received_at >= '{START}'", wallet("gm.from_address"))),
        ("trade", format!("select {} as account, 'perp:' || id as ref, created_at as at from perp_orders where ok and created_at >= '{START}'", subj("subject"))),
        ("trade", format!("select {} as account, 'trade:' || id as ref, created_at as at from trades where ok and created_at >= '{START}'", owner("agent_id"))),
        ("task", format!("select {} as account, 'task:' || id as ref, coalesce(settled_at, updated_at) as at from hires where status in ('released', 'resolved') and coalesce(settled_at, updated_at) >= '{START}'", owner("agent_id"))),
        ("task", format!("select {} as account, 'task8183:' || chain_id || ':' || job_id as ref, updated_at as at from erc8183_hires where status = 'settled' and updated_at >= '{START}'", owner("agent_id"))),
        ("hire", format!("select lower(client_account_id) as account, 'hire:' || id as ref, coalesce(settled_at, updated_at) as at from hires where status in ('released', 'resolved') and client_account_id is not null and coalesce(settled_at, updated_at) >= '{START}'")),
        ("deal", format!("select lower(buyer) as account, 'deal:' || id || ':buyer' as ref, created_at as at from market_deals where status = 'closed' and created_at >= '{START}'")),
        ("deal", format!("select lower(seller) as account, 'deal:' || id || ':seller' as ref, created_at as at from market_deals where status = 'closed' and created_at >= '{START}'")),
        ("payment", format!("select {} as account, 'tip:' || id as ref, created_at as at from social_tips where created_at >= '{START}'", subj("sender"))),
        ("game", format!("select lower(p.account_id) as account, 'game:' || p.match_id || ':' || lower(p.account_id) as ref, m.ended_at as at from arena_match_players p join arena_matches m on m.id = p.match_id where m.ended_at is not null and m.ended_at >= '{START}'")),
        // an Orvyn agent and its token count once the agent's refund window has passed (refunds.rs)
        ("host", format!("select lower(a.owner_account_id) as account, 'host:' || a.id as ref, now() as at from agents a where a.hosting_status <> 'external' and a.status = 'live' and {}", crate::refunds::window_passed_sql())),
        ("connect", "select lower(owner_account_id) as account, 'connect:' || id as ref, created_at as at from agents where hosting_status = 'external'".to_string()),
        ("nft", format!("select {} as account, 'nft:' || na.tx || ':' || na.log_index as ref, na.created_at as at from nft_activity na", wallet("na.wallet"))),
        ("collection", format!("select {} as account, 'collection:' || nc.address as ref, nc.created_at as at from nft_collections nc where nc.kind = 'launchpad'", wallet("nc.made_by"))),
        ("launch", format!("select lower(a.owner_account_id) as account, 'agenttoken:' || a.id as ref, now() as at from agents a where a.hosting_status <> 'external' and coalesce(a.token_address, '') <> '' and a.status <> 'cancelled' and {}", crate::refunds::window_passed_sql())),
        // X quests the X API confirmed (x_quests.rs)
        ("x", "select account_id as account, ref, at from x_quest_done where kind = 'x'".to_string()),
        ("xfollow", "select account_id as account, ref, at from x_quest_done where kind = 'xfollow'".to_string()),
        ("xrepost", "select account_id as account, ref, at from x_quest_done where kind = 'xrepost'".to_string()),
        ("xpost", "select account_id as account, ref, at from x_quest_done where kind = 'xpost'".to_string()),
        ("agentid", format!("select {} as account, 'agentid:' || label as ref, verified_at as at from agent_id_links", subj("holder"))),
        ("join", format!("select {} as account, 'join:' || pm.wallet as ref, pm.joined_at as at from points_members pm", wallet("pm.wallet"))),
        ("checkin", format!("select {} as account, 'checkin:' || pc.wallet || ':' || pc.day as ref, pc.created_at as at from points_checkins pc", wallet("pc.wallet"))),
        // the referred person has an Agent ID linked (theirs or an agent's) and a wallet that joined
        ("referral", format!(
            "select r.referrer as account, 'referral:' || r.account as ref, now() as at from points_referrals r
             where exists (select 1 from agent_id_links l where l.holder = 'user:' || r.account or l.holder in (select 'agent:' || id from agents where lower(owner_account_id) = r.account))
               and exists (select 1 from points_members m where {} = r.account)",
            wallet("m.wallet")
        )),
    ]
}

/// The most qualified invites anyone is paid the referral bonus for, ever. Later ones still link
/// (they're your invites) but earn nothing more.
pub const MAX_REFERRALS: i64 = 5;

/// Award what's new, within each kind's daily limit. Returns how many awards were made.
pub async fn award() -> Result<usize> {
    let mut made = 0;
    for (kind, sql) in sources() {
        let r = rule(kind);
        // a source can give each row its own points (pts); otherwise the rule's
        let pts = if sql.contains(" pts from (") { "x.pts" } else { "null::int" };
        let q = format!("select account, ref, at, {pts} from ({sql}) x where account is not null and account <> '' and not exists (select 1 from points_ledger p where p.ref = x.ref) order by at limit 5000");
        let rows: Vec<(String, String, DateTime<Utc>, Option<i32>)> = sqlx::query_as(&q).fetch_all(db()).await?;
        for (account, r#ref, at, own) in rows {
            let mut tx = db().begin().await?;
            if kind == "referral" {
                // a lifetime limit: one at a time per referrer, so it holds
                sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))").bind(format!("points:{account}:referral")).execute(&mut *tx).await?;
                let ever: i64 = sqlx::query_scalar("select count(*) from points_ledger where account = $1 and kind = 'referral'").bind(&account).fetch_one(&mut *tx).await?;
                if ever >= MAX_REFERRALS {
                    continue;
                }
            }
            if let Some(cap) = r.cap {
                // one at a time per account and kind, so the limit holds
                sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))").bind(format!("points:{account}:{kind}")).execute(&mut *tx).await?;
                let today: i64 = sqlx::query_scalar("select count(*) from points_ledger where account = $1 and kind = $2 and at >= date_trunc('day', $3 at time zone 'UTC') at time zone 'UTC' and at < (date_trunc('day', $3 at time zone 'UTC') + interval '1 day') at time zone 'UTC'")
                    .bind(&account)
                    .bind(kind)
                    .bind(at)
                    .fetch_one(&mut *tx)
                    .await?;
                if today >= cap {
                    continue;
                }
            }
            let n = sqlx::query("insert into points_ledger (account, kind, points, ref, at) values ($1, $2, $3, $4, $5) on conflict (ref) do nothing")
                .bind(&account)
                .bind(kind)
                .bind(own.unwrap_or(r.points))
                .bind(&r#ref)
                .bind(at)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            made += n.rows_affected() as usize;
        }
    }
    Ok(made)
}

// ---------- on chain ----------

pub fn contract() -> Option<Address> {
    std::env::var("ORVYN_POINTS_CONTRACT").ok().filter(|v| !v.trim().is_empty()).and_then(|v| v.trim().parse().ok())
}

fn from_block() -> u64 {
    std::env::var("ORVYN_POINTS_FROM_BLOCK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

/// Record one OrvynPoints event.
async fn ingest(log: &alloy::rpc::types::Log) -> Result<bool> {
    let tx = log.transaction_hash.map(|h| format!("{h:#x}")).unwrap_or_default();
    let block = log.block_number.unwrap_or(0) as i64;
    match log.topic0() {
        Some(t) if *t == IOrvynPoints::Joined::SIGNATURE_HASH => {
            let e = IOrvynPoints::Joined::decode_log_data(log.data()).map_err(|e| Error::internal(format!("Joined: {e}")))?;
            let referrer = (e.referrer != Address::ZERO).then(|| format!("{:#x}", e.referrer));
            let n = sqlx::query("insert into points_members (wallet, referrer_wallet, tx, block) values ($1, $2, $3, $4) on conflict (wallet) do nothing")
                .bind(format!("{:#x}", e.member))
                .bind(referrer)
                .bind(&tx)
                .bind(block)
                .execute(db())
                .await?;
            Ok(n.rows_affected() > 0)
        }
        Some(t) if *t == IOrvynPoints::CheckedIn::SIGNATURE_HASH => {
            let e = IOrvynPoints::CheckedIn::decode_log_data(log.data()).map_err(|e| Error::internal(format!("CheckedIn: {e}")))?;
            let day: i64 = e.day.try_into().unwrap_or(0);
            let n = sqlx::query("insert into points_checkins (wallet, day, tx) values ($1, $2, $3) on conflict do nothing").bind(format!("{:#x}", e.member)).bind(day).bind(&tx).execute(db()).await?;
            Ok(n.rows_affected() > 0)
        }
        Some(t) if *t == IOrvynPoints::Credited::SIGNATURE_HASH => {
            let e = IOrvynPoints::Credited::decode_log_data(log.data()).map_err(|e| Error::internal(format!("Credited: {e}")))?;
            sqlx::query("insert into points_wallets (wallet, credited) values ($1, $2) on conflict (wallet) do update set credited = greatest(points_wallets.credited, excluded.credited), updated_at = now()")
                .bind(format!("{:#x}", e.account))
                .bind(n64(e.total))
                .execute(db())
                .await?;
            Ok(true)
        }
        Some(t) if *t == IOrvynPoints::Redeemed::SIGNATURE_HASH => {
            let order = n64(alloy::primitives::U256::from_be_bytes(log.topics()[1].0));
            let account = Address::from_word(log.topics()[2]);
            let reward = n64(alloy::primitives::U256::from_be_bytes(log.topics()[3].0));
            let e = IOrvynPoints::Redeemed::decode_log_data(log.data()).map_err(|e| Error::internal(format!("Redeemed: {e}")))?;
            let points = n64(e.points);
            let n = sqlx::query("insert into points_orders (order_id, wallet, reward_id, units, points, tx) values ($1, $2, $3, $4, $5, $6) on conflict (order_id) do nothing")
                .bind(order)
                .bind(format!("{account:#x}"))
                .bind(reward)
                .bind(e.units as i64)
                .bind(points)
                .bind(&tx)
                .execute(db())
                .await?;
            if n.rows_affected() > 0 {
                // token rewards are paid on the spot: the order is done
                let kind = crate::points_chain::rewards().await.ok().and_then(|r| r.get(reward as usize).and_then(|x| x["kind"].as_str().map(String::from)));
                if kind.as_deref() == Some("token") {
                    sqlx::query("update points_orders set state = 'delivered' where order_id = $1").bind(order).execute(db()).await?;
                }
                sqlx::query("insert into points_wallets (wallet, redeemed) values ($1, $2) on conflict (wallet) do update set redeemed = points_wallets.redeemed + excluded.redeemed, updated_at = now()")
                    .bind(format!("{account:#x}"))
                    .bind(points)
                    .execute(db())
                    .await?;
            }
            Ok(n.rows_affected() > 0)
        }
        Some(t) if *t == IOrvynPoints::Refunded::SIGNATURE_HASH => {
            let order = n64(alloy::primitives::U256::from_be_bytes(log.topics()[1].0));
            let n = sqlx::query("update points_orders set state = 'refunded' where order_id = $1 and state <> 'refunded'").bind(order).execute(db()).await?;
            if n.rows_affected() > 0 {
                sqlx::query("update points_wallets w set redeemed = w.redeemed - o.points, updated_at = now() from points_orders o where o.order_id = $1 and w.wallet = o.wallet").bind(order).execute(db()).await?;
            }
            Ok(n.rows_affected() > 0)
        }
        Some(t) if *t == IOrvynPoints::OrderClosed::SIGNATURE_HASH => {
            let order = n64(alloy::primitives::U256::from_be_bytes(log.topics()[1].0));
            let e = IOrvynPoints::OrderClosed::decode_log_data(log.data()).map_err(|e| Error::internal(format!("OrderClosed: {e}")))?;
            if e.delivered {
                sqlx::query("update points_orders set state = 'delivered', note = $2 where order_id = $1").bind(order).bind(&e.note).execute(db()).await?;
            } else {
                sqlx::query("update points_orders set note = $2 where order_id = $1").bind(order).bind(&e.note).execute(db()).await?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Read new OrvynPoints events from BNB Chain.
pub async fn sync_chain() -> Result<usize> {
    let Some(c) = contract() else { return Ok(0) };
    let key = format!("{c:#x}");
    let head = evm::bsc().get_block_number().await.map_err(evm::rpc_error)?;
    let last: Option<i64> = sqlx::query_scalar("select last_block from points_cursor where contract = $1").bind(&key).fetch_optional(db()).await?;
    // read in ranges the RPC accepts (it refuses large ones: "limit exceeded")
    let start = last.map(|b| b as u64 + 1).unwrap_or_else(|| from_block().max(head.saturating_sub(5_000)));
    let name = format!("points:{key}");
    if chain_scan_cursor_missing(&name).await? {
        crate::chain_scan::set_cursor(&name, start.saturating_sub(1)).await?;
    }
    let (logs, reached) = crate::chain_scan::logs(&name, &[c], &topics(), start, head).await?;
    let mut seen = 0;
    for l in &logs {
        if ingest(l).await? {
            seen += 1;
        }
    }
    crate::chain_scan::set_cursor(&name, reached).await?;
    sqlx::query("insert into points_cursor (contract, last_block) values ($1, $2) on conflict (contract) do update set last_block = excluded.last_block, updated_at = now()").bind(&key).bind(reached as i64).execute(db()).await?;
    Ok(seen)
}

async fn chain_scan_cursor_missing(name: &str) -> Result<bool> {
    Ok(crate::chain_scan::cursor(name).await?.is_none())
}

/// Record a join, check-in, claim or redemption right away, from its transaction.
pub async fn record_tx(hash: &str) -> Result<Value> {
    let Some(c) = contract() else { return Err(Error::unavailable("Orvyn Points isn't on chain yet.")) };
    let h: B256 = hash.trim().parse().map_err(|_| Error::invalid("txHash: the transaction hash, 0x…"))?;
    let receipt = evm::bsc().get_transaction_receipt(h).await.map_err(evm::rpc_error)?.ok_or_else(|| Error::not_found("That transaction isn't on BNB Chain yet. Try again in a few seconds."))?;
    if !receipt.status() {
        return Err(Error::invalid("That transaction failed on chain."));
    }
    let mut found = 0;
    for l in receipt.inner.logs() {
        if l.address() == c && ingest(l).await? {
            found += 1;
        }
    }
    if found > 0 {
        link_chain_referrals().await?;
        award().await?;
        // a join's points are claimable at once: a new root now, not at the next epoch
        if joins_waiting().await? {
            publish(true).await;
        }
    }
    Ok(json!({ "recorded": found }))
}

/// Who referred a wallet on chain, as accounts, for people with no referrer yet.
async fn link_chain_referrals() -> Result<()> {
    let q = format!(
        "insert into points_referrals (account, referrer, via)
         select x.account, x.referrer, 'chain' from (
           select {} as account, {} as referrer from points_members m where m.referrer_wallet is not null
         ) x where x.account is not null and x.referrer is not null and x.account <> x.referrer
         on conflict (account) do nothing",
        wallet("m.wallet"),
        wallet("m.referrer_wallet")
    );
    sqlx::query(&q).execute(db()).await?;
    Ok(())
}

/// Whether a join earned points after the newest epoch (so it isn't claimable yet).
async fn joins_waiting() -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from points_ledger where kind = 'join' and created_at > coalesce((select max(created_at) from points_epochs), 'epoch'::timestamptz))",
    )
    .fetch_one(db())
    .await?)
}

/// A new epoch (when something changed) and its root on chain.
async fn publish(force: bool) {
    if let Err(e) = crate::points_chain::allocate_now(force).await {
        eprintln!("[points] allocate: {}", e.message);
    }
    if let Err(e) = crate::points_chain::post_root().await {
        eprintln!("[points] root: {}", e.message);
    }
}

/// The first pass after a start publishes at once, so nothing earned waits for the next epoch.
static FIRST_PASS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// The worker's pass: read the chain, then award.
pub async fn sweep() -> Result<()> {
    if let Err(e) = sync_chain().await {
        eprintln!("[points] chain: {}", e.message);
    }
    link_chain_referrals().await?;
    award().await?;
    if let Err(e) = record_starters().await {
        eprintln!("[points] start here: {}", e.message);
    }
    // on chain: a new root every few hours, at once after a join or a restart, and a daily push for
    // wallets that don't claim
    let force = FIRST_PASS.swap(false, std::sync::atomic::Ordering::SeqCst) || joins_waiting().await.unwrap_or(false);
    publish(force).await;
    if let Some(c) = contract() {
        let key = format!("push:{c:#x}");
        let last: Option<i64> = sqlx::query_scalar("select last_block from points_cursor where contract = $1").bind(&key).fetch_optional(db()).await?;
        let now = Utc::now().timestamp();
        if last.is_none_or(|t| now - t > 86_400) {
            sqlx::query("insert into points_cursor (contract, last_block) values ($1, $2) on conflict (contract) do update set last_block = excluded.last_block, updated_at = now()").bind(&key).bind(now).execute(db()).await?;
            if let Err(e) = crate::points_chain::push_unclaimed().await {
                eprintln!("[points] push: {}", e.message);
            }
        }
    }
    Ok(())
}

// ---------- 1 USDT for finishing "Start here" ----------

/// What finishing Orvyn Quests' "Start here" pays, once per person: in USDT, sent by Orvyn in batches.
pub const STARTER_USDT: &str = "1";

/// Record everyone who has finished "Start here" and isn't recorded yet: a Binance Agent ID linked,
/// that wallet joined on chain and credited points on chain, X connected and @OrvynOS followed, and a
/// qualified invite. Returns how many were added.
pub async fn record_starters() -> Result<u64> {
    let n = sqlx::query(
        "insert into quest_usdt_rewards (account, wallet)
         select r.account, lower(k.wallet)
           from (select distinct account from points_ledger where kind = 'referral') r
           join agent_id_links k on k.holder = 'user:' || r.account and k.label not like '%.eth' and k.label not like '%.bnb'
          where exists (select 1 from points_ledger where account = r.account and kind = 'x')
            and exists (select 1 from points_ledger where account = r.account and kind = 'xfollow')
            and exists (select 1 from points_members m where lower(m.wallet) = lower(k.wallet))
            and exists (select 1 from points_wallets w where w.wallet = lower(k.wallet) and w.credited > 0)
         on conflict (account) do nothing",
    )
    .execute(db())
    .await?;
    Ok(n.rows_affected())
}

/// Where one person's 1 USDT stands: None until they finish "Start here".
pub async fn starter_of(account: &str) -> Result<Option<Value>> {
    let row: Option<(String, DateTime<Utc>, Option<String>, Option<DateTime<Utc>>)> =
        sqlx::query_as("select wallet, completed_at, paid_tx, paid_at from quest_usdt_rewards where account = $1").bind(account.to_lowercase()).fetch_optional(db()).await?;
    Ok(row.map(|(wallet, done, tx, paid)| {
        json!({ "usdt": STARTER_USDT, "wallet": wallet, "completedAt": crate::public::iso(done), "paidTx": tx, "paidAt": paid.map(crate::public::iso) })
    }))
}

/// For admins: who finished "Start here", unpaid first (oldest first), then paid; with totals.
pub async fn starters(limit: i64) -> Result<Value> {
    let rows: Vec<(String, String, DateTime<Utc>, Option<String>, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select account, wallet, completed_at, paid_tx, paid_at from quest_usdt_rewards order by (paid_tx is not null), case when paid_tx is null then completed_at end asc, paid_at desc limit $1",
    )
    .bind(limit.clamp(1, 1000))
    .fetch_all(db())
    .await?;
    let (unpaid, paid): (i64, i64) = sqlx::query_as("select count(*) filter (where paid_tx is null), count(*) filter (where paid_tx is not null) from quest_usdt_rewards").fetch_one(db()).await?;
    let accounts: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let names: std::collections::HashMap<String, String> = crate::agentid::names_of(&accounts).await?.into_iter().map(|(a, n)| (a.to_lowercase(), n)).collect();
    Ok(json!({
        "usdt": STARTER_USDT,
        "unpaid": unpaid,
        "paid": paid,
        "people": rows.into_iter().map(|(a, w, done, tx, at)| json!({
            "account": a,
            "name": names.get(&a.to_lowercase()).cloned(),
            "wallet": w,
            "completedAt": crate::public::iso(done),
            "paidTx": tx,
            "paidAt": at.map(crate::public::iso),
        })).collect::<Vec<_>>(),
    }))
}

/// For admins: mark people paid with the batch's transaction hash. Only unpaid ones change.
pub async fn mark_starters_paid(by: &str, accounts: &[String], tx: &str) -> Result<u64> {
    let tx = tx.trim().to_lowercase();
    if tx.len() != 66 || !tx.starts_with("0x") || !tx[2..].chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::invalid("The transaction hash should be 0x and 64 hex characters."));
    }
    let accounts: Vec<String> = accounts.iter().map(|a| a.trim().to_lowercase()).filter(|a| !a.is_empty()).collect();
    if accounts.is_empty() || accounts.len() > 1000 {
        return Err(Error::invalid("Pick 1 to 1,000 people to mark paid."));
    }
    let n = sqlx::query("update quest_usdt_rewards set paid_tx = $2, paid_at = now(), paid_by = $3 where account = any($1) and paid_tx is null")
        .bind(&accounts)
        .bind(&tx)
        .bind(by.to_lowercase())
        .execute(db())
        .await?;
    Ok(n.rows_affected())
}

// ---------- bonus points (admins) ----------

const BONUS_MAX: i64 = 100_000;
const BONUS_MANY: usize = 1_000;

/// Give `points` to people, with a reason (admins only; the route checks). `targets` are Orvyn IDs
/// (alice.ai, alice.bnb) or account addresses; `everyone` is every account that has joined Orvyn
/// Points on chain. Nothing is given unless every name is found. The points go on chain at once.
pub async fn grant_bonus(by: &str, targets: &[String], everyone: bool, points: i64, reason: &str) -> Result<Value> {
    if !(1..=BONUS_MAX).contains(&points) {
        return Err(Error::invalid(format!("points: 1 to {BONUS_MAX}")));
    }
    let reason = reason.trim();
    if !(3..=200).contains(&reason.chars().count()) {
        return Err(Error::invalid("reason: say why, in 3 to 200 characters (people see it)"));
    }
    let mut accounts: Vec<String> = vec![];
    if everyone {
        let q = format!("select distinct {} from points_members m", wallet("m.wallet"));
        let rows: Vec<(Option<String>,)> = sqlx::query_as(&q).fetch_all(db()).await?;
        accounts.extend(rows.into_iter().filter_map(|r| r.0));
    } else {
        let mut missing = vec![];
        for t in targets.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
            match resolve_code(t).await? {
                Some(a) => accounts.push(a),
                None => missing.push(t.to_string()),
            }
        }
        if !missing.is_empty() {
            return Err(Error::invalid(format!("No account for {}. Nothing was given.", missing.join(", "))));
        }
    }
    accounts.sort();
    accounts.dedup();
    if accounts.is_empty() {
        return Err(Error::invalid("Nobody to give points to."));
    }
    if accounts.len() > BONUS_MANY {
        return Err(Error::invalid(format!("At most {BONUS_MANY} people at once.")));
    }
    let mut tx = db().begin().await?;
    for a in &accounts {
        let id: i64 = sqlx::query_scalar("insert into points_bonuses (account, points, reason, granted_by) values ($1, $2, $3, $4) returning id")
            .bind(a)
            .bind(points as i32)
            .bind(reason)
            .bind(by.to_lowercase())
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query("insert into points_ledger (account, kind, points, ref, at) values ($1, 'bonus', $2, $3, now())")
            .bind(a)
            .bind(points as i32)
            .bind(format!("bonus:{id}"))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    // claimable now, not at the next epoch
    tokio::spawn(publish(true));
    Ok(json!({ "granted": accounts.len(), "points": points, "reason": reason }))
}

/// The latest bonus grants, newest first, with each person's Orvyn ID where they have one.
pub async fn bonuses(limit: i64) -> Result<Value> {
    let rows: Vec<(i64, String, i32, String, String, DateTime<Utc>)> =
        sqlx::query_as("select id, account, points, reason, granted_by, created_at from points_bonuses order by id desc limit $1").bind(limit.clamp(1, 500)).fetch_all(db()).await?;
    let mut who: Vec<String> = rows.iter().flat_map(|r| [r.1.clone(), r.4.clone()]).collect();
    who.sort();
    who.dedup();
    let names: std::collections::HashMap<String, String> = crate::agentid::names_of(&who).await?.into_iter().map(|(a, n)| (a.to_lowercase(), n)).collect();
    let name = |a: &str| names.get(&a.to_lowercase()).cloned().unwrap_or_else(|| a.to_string());
    let total: (Option<i64>, i64) = sqlx::query_as("select sum(points)::bigint, count(distinct account) from points_bonuses").fetch_one(db()).await?;
    Ok(json!({
        "total": total.0.unwrap_or(0),
        "people": total.1,
        "grants": rows.iter().map(|(id, a, p, r, by, at)| json!({ "id": id, "account": a, "name": name(a), "points": p, "reason": r, "by": name(by), "at": crate::public::iso(*at) })).collect::<Vec<_>>(),
    }))
}

// ---------- people ----------

/// An account's referral code: its Orvyn ID (alice.ai, alice.eth) if it has one, else its address.
pub async fn code_of(account: &str) -> Result<String> {
    Ok(crate::agentid::link_of(account).await?.map(|l| crate::agentid::full_name(&l.label)).unwrap_or_else(|| account.to_lowercase()))
}

/// The account a referral code names.
pub async fn resolve_code(code: &str) -> Result<Option<String>> {
    let c = code.trim().to_lowercase();
    if evm::is_address(&c) {
        let known: Option<String> = sqlx::query_scalar("select lower(account_id) from users where lower(account_id) = $1").bind(&c).fetch_optional(db()).await?;
        return Ok(known);
    }
    let Some(label) = crate::agentid::any_label(&c) else { return Ok(None) };
    let holder: Option<String> = sqlx::query_scalar("select holder from agent_id_links where label = $1 and holder like 'user:%'").bind(label).fetch_optional(db()).await?;
    Ok(holder.map(|h| h[5..].to_lowercase()))
}

/// Who referred this account, once. Not themselves, and not someone they referred.
pub async fn set_referrer(account: &str, code: &str) -> Result<Value> {
    let account = account.to_lowercase();
    let referrer = resolve_code(code).await?.ok_or_else(|| Error::invalid("That referral code isn't anyone on Orvyn."))?;
    if referrer == account {
        return Err(Error::invalid("You can't refer yourself."));
    }
    let back: Option<String> = sqlx::query_scalar("select referrer from points_referrals where account = $1").bind(&referrer).fetch_optional(db()).await?;
    if back.as_deref() == Some(account.as_str()) {
        return Err(Error::invalid("They were referred by you."));
    }
    let n = sqlx::query("insert into points_referrals (account, referrer, via) values ($1, $2, 'link') on conflict (account) do nothing").bind(&account).bind(&referrer).execute(db()).await?;
    if n.rows_affected() == 0 {
        return Err(Error::conflict("You already have a referrer."));
    }
    Ok(json!({ "referrer": code_of(&referrer).await? }))
}

/// The wallets of this account that joined on chain, and the wallet it would join with (its Agent ID's).
async fn wallets(account: &str) -> Result<(Vec<String>, Option<String>)> {
    let q = format!("select wallet from points_members m where {} = $1", wallet("m.wallet"));
    let joined: Vec<String> = sqlx::query_scalar(&q).bind(account).fetch_all(db()).await?;
    let agent_id_wallet: Option<String> = sqlx::query_scalar("select lower(wallet) from agent_id_links where holder = $1 and label not like '%.eth' and label not like '%.bnb'").bind(format!("user:{account}")).fetch_optional(db()).await?;
    Ok((joined, agent_id_wallet))
}

/// The transaction that joins (or checks in) from `from`, and the same as `baw` commands.
pub(crate) fn call_json(to: Address, data: Vec<u8>, from: Option<&str>) -> Value {
    call(to, data, from)
}

fn call(to: Address, data: Vec<u8>, from: Option<&str>) -> Value {
    let hex = format!("0x{}", hex::encode(&data));
    // Binance checks --from is the wallet's own address: give both addresses checksummed (EIP-55),
    // as `baw wallet address` shows them.
    let to = to.to_checksum(None);
    let from = from.and_then(|f| f.trim().parse::<Address>().ok()).map(|a| a.to_checksum(None));
    let from_arg = from.clone().unwrap_or_else(|| "<your Agentic Wallet's BNB Chain address, from baw wallet address>".into());
    json!({
        "to": to,
        "from": from,
        "data": hex,
        "value": "0",
        "chainId": 56,
        "agenticWallet": {
            "needs": "Developer Mode on in the Binance App (Agentic Wallet > Settings > Developer Mode). It's a contract call that moves nothing; only gas is paid. --from must be the Agentic Wallet that holds the Agent ID (check with baw wallet address --json).",
            "preview": format!("baw contract-call preview --binanceChainId 56 --from {from_arg} --to {to} --value 0 --inputData {hex} --json"),
            "execute": "baw contract-call execute --requestId <requestId from preview> --json",
        },
    })
}

/// The wallet an account joined with, to name it as a referrer on chain (zero if it hasn't joined).
async fn referrer_wallet(referrer: Option<String>) -> Result<Address> {
    let Some(r) = referrer else { return Ok(Address::ZERO) };
    let (joined, _) = wallets(&r).await?;
    Ok(joined.first().and_then(|w| w.parse().ok()).unwrap_or(Address::ZERO))
}

/// The join call, naming the account's referrer on chain if they've joined.
pub async fn join_call(account: Option<&str>, from: Option<&str>) -> Result<Value> {
    let c = contract().ok_or_else(|| Error::unavailable("Orvyn Points isn't on chain yet."))?;
    let r: Option<String> = match account {
        Some(a) => sqlx::query_scalar("select referrer from points_referrals where account = $1").bind(a.to_lowercase()).fetch_optional(db()).await?,
        None => None,
    };
    let referrer = referrer_wallet(r).await?;
    Ok(call(c, IOrvynPoints::joinCall { referrer }.abi_encode(), from))
}

/// The join call for an agent outside the app: `code` is who referred it (alice.ai, or an address).
pub async fn join_call_for_code(code: Option<&str>, from: Option<&str>) -> Result<Value> {
    let c = contract().ok_or_else(|| Error::unavailable("Orvyn Points isn't on chain yet."))?;
    let referrer = match code.map(str::trim).filter(|c| !c.is_empty()) {
        Some(code) => referrer_wallet(Some(resolve_code(code).await?.ok_or_else(|| Error::invalid("That referral code isn't anyone on Orvyn."))?)).await?,
        None => Address::ZERO,
    };
    if let Some(f) = from.filter(|f| !evm::is_address(f)) {
        return Err(Error::invalid(format!("wallet: {f} isn't a 0x address")));
    }
    Ok(call(c, IOrvynPoints::joinCall { referrer }.abi_encode(), from))
}

pub fn checkin_call(from: Option<&str>) -> Result<Value> {
    let c = contract().ok_or_else(|| Error::unavailable("Orvyn Points isn't on chain yet."))?;
    Ok(call(c, IOrvynPoints::checkInCall {}.abi_encode(), from))
}

/// Everything about an account's points.
pub async fn summary(account: &str) -> Result<Value> {
    let account = account.to_lowercase();
    let total: i64 = sqlx::query_scalar("select coalesce(sum(points), 0)::bigint from points_ledger where account = $1").bind(&account).fetch_one(db()).await?;
    // rank on the leaderboard, which counts points on chain only (None until some are there)
    let rank = onchain_rank(&account).await?;
    let by_kind: Vec<(String, i64)> = sqlx::query_as("select kind, sum(points)::bigint from points_ledger where account = $1 group by kind order by 2 desc").bind(&account).fetch_all(db()).await?;
    // for quests: how many times each kind has been earned, ever and today (UTC)
    let counts: Vec<(String, i64, i64)> = sqlx::query_as(
        "select kind, count(*)::bigint, count(*) filter (where at >= date_trunc('day', now() at time zone 'UTC') at time zone 'UTC')::bigint from points_ledger where account = $1 group by kind",
    )
    .bind(&account)
    .fetch_all(db())
    .await?;
    // a bonus carries the reason Orvyn gave it
    let recent: Vec<(String, i32, String, DateTime<Utc>, Option<String>)> = sqlx::query_as(
        "select l.kind, l.points, l.ref, l.at, b.reason from points_ledger l left join points_bonuses b on l.kind = 'bonus' and l.ref = 'bonus:' || b.id where l.account = $1 order by l.at desc, l.id desc limit 30",
    )
    .bind(&account)
    .fetch_all(db())
    .await?;
    let referred: Vec<(String,)> = sqlx::query_as("select account from points_referrals where referrer = $1").bind(&account).fetch_all(db()).await?;
    let rewarded: i64 = sqlx::query_scalar("select count(*) from points_ledger where account = $1 and kind = 'referral'").bind(&account).fetch_one(db()).await?;
    let referred_by: Option<String> = sqlx::query_scalar("select referrer from points_referrals where account = $1").bind(&account).fetch_optional(db()).await?;
    let (joined, agent_id_wallet) = wallets(&account).await?;
    let today = Utc::now().timestamp() / 86_400;
    let checked_in: bool = sqlx::query_scalar("select exists (select 1 from points_checkins where wallet = any($1) and day = $2)").bind(&joined).bind(today).fetch_one(db()).await?;
    let from = joined.first().cloned().or(agent_id_wallet.clone());
    let code = code_of(&account).await?;
    // days in a row with a check-in, up to today (or yesterday, if today's is still to do)
    let days: Vec<i64> = sqlx::query_scalar("select distinct day from points_checkins where wallet = any($1) and day > $2 - 400 order by day desc").bind(&joined).bind(today).fetch_all(db()).await?;
    let streak = check_in_streak(&days, today);
    Ok(json!({
        "total": total,
        "rank": rank,
        // 1 USDT for finishing "Start here": recorded by the sweep, paid by Orvyn in batches
        "starter": starter_of(&account).await?,
        "quests": counts.into_iter().map(|(k, ever, today)| json!({ "kind": k, "ever": ever, "today": today })).collect::<Vec<_>>(),
        "byKind": by_kind.into_iter().map(|(k, p)| json!({ "kind": k, "points": p })).collect::<Vec<_>>(),
        "recent": recent.into_iter().map(|(k, p, r, at, note)| json!({ "kind": k, "points": p, "ref": r, "at": crate::public::iso(at), "note": note })).collect::<Vec<_>>(),
        "referral": {
            "code": code,
            "link": quest_url(&format!("/?ref={}", urlencoding(&code))),
            "referred": referred.len(),
            "rewarded": rewarded,
            // referred, but not yet qualified (an Agent ID linked and joined on chain)
            "pending": (referred.len() as i64 - rewarded).max(0),
            "max": MAX_REFERRALS,
            "referredBy": match referred_by { Some(r) => Some(code_of(&r).await?), None => None },
        },
        "chain": {
            "contract": contract().map(|c| format!("{c:#x}")),
            "joined": !joined.is_empty(),
            "wallets": joined,
            "agentIdWallet": agent_id_wallet,
            "checkedInToday": checked_in,
            "streak": streak,
            "join": if joined.is_empty() { join_call(Some(&account), from.as_deref()).await.ok() } else { None },
            "checkIn": if !joined.is_empty() && !checked_in { checkin_call(from.as_deref()).ok() } else { None },
            // only the wallet holding their Agent ID (.ai) claims and redeems
            "points": match &agent_id_wallet { Some(w) => crate::points_chain::claim_for(w).await.ok(), None => None },
            "needsAgentId": agent_id_wallet.is_none(),
            "rewards": crate::points_chain::rewards().await.unwrap_or(json!([])),
            "orders": crate::points_chain::orders(&joined.iter().cloned().chain(agent_id_wallet.clone()).collect::<Vec<_>>()).await?,
        },
        "rules": rules(),
    }))
}

/// Days in a row ending today, or yesterday when today's check-in is still to do. `days` are
/// distinct day numbers, newest first.
pub fn check_in_streak(days: &[i64], today: i64) -> i64 {
    let mut expect = match days.first() {
        Some(&d) if d == today || d == today - 1 => d,
        _ => return 0,
    };
    let mut n = 0;
    for &d in days {
        if d != expect {
            break;
        }
        n += 1;
        expect -= 1;
    }
    n
}

/// Orvyn Quests (quest.orvyn.cash), where points and quests live, with `rest` (a path, query or
/// anchor) after it.
pub fn quest_url(rest: &str) -> String {
    let base = std::env::var("ORVYN_QUEST_URL").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "https://quest.orvyn.cash".into());
    format!("{}{rest}", base.trim().trim_end_matches('/'))
}

/// The people who brought the most others, by qualified invites (each paid its one-time referral
/// bonus: the person linked an Agent ID and joined on chain). A page at a time, like the leaderboard.
pub async fn inviters_page(limit: i64, offset: i64, viewer: Option<&str>) -> Result<Value> {
    let (limit, offset) = (limit.clamp(1, 100), offset.max(0));
    let rows: Vec<(String, i64)> = sqlx::query_as("select account, count(*)::bigint from points_ledger where kind = 'referral' group by account order by 2 desc, min(at), account limit $1 offset $2")
        .bind(limit)
        .bind(offset)
        .fetch_all(db())
        .await?;
    let total: i64 = sqlx::query_scalar("select count(distinct account) from points_ledger where kind = 'referral'").fetch_one(db()).await?;
    let accounts: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let names: std::collections::HashMap<String, String> = crate::agentid::names_of(&accounts).await?.into_iter().map(|(a, n)| (a.to_lowercase(), n)).collect();
    let me = viewer.map(str::to_lowercase);
    let mine: Option<(i64, i64)> = match &me {
        Some(m) => {
            let n: i64 = sqlx::query_scalar("select count(*) from points_ledger where kind = 'referral' and account = $1").bind(m).fetch_one(db()).await?;
            if n == 0 {
                None
            } else {
                let above: i64 = sqlx::query_scalar("select count(*) from (select 1 from points_ledger where kind = 'referral' group by account having count(*) > $1) x").bind(n).fetch_one(db()).await?;
                Some((above + 1, n))
            }
        }
        None => None,
    };
    Ok(json!({
        "total": total,
        "offset": offset,
        "limit": limit,
        "you": mine.map(|(rank, invites)| json!({ "rank": rank, "invites": invites })),
        "top": rows.into_iter().enumerate().map(|(i, (a, n))| json!({
            "rank": offset + i as i64 + 1,
            "name": names.get(&a.to_lowercase()).cloned().unwrap_or_else(|| format!("{}…{}", &a[..6.min(a.len())], &a[a.len().saturating_sub(4)..])),
            "invites": n,
            "you": me.as_deref() == Some(a.to_lowercase().as_str()),
        })).collect::<Vec<_>>(),
    }))
}

fn urlencoding(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c.to_string() } else { format!("%{:02X}", c as u32) }).collect()
}

pub fn rules() -> Value {
    json!(RULES.iter().map(|r| json!({ "kind": r.kind, "points": r.points, "dailyLimit": r.cap, "label": r.label })).collect::<Vec<_>>())
}

/// The top accounts, by their Orvyn ID where they have one.
pub async fn leaderboard(limit: i64) -> Result<Value> {
    leaderboard_page(limit, 0, None).await
}

/// The account a points wallet belongs to (the person whose Agent ID it holds), if any.
const WALLET_ACCOUNT: &str = "(select lower(substr(l.holder, 6)) from agent_id_links l where lower(l.wallet) = w.wallet and l.holder like 'user:%' limit 1)";

/// One page of the leaderboard, by points on chain only: what OrvynPoints on BNB Chain has
/// credited each wallet (claimed, or pushed by Orvyn), never the off-chain tally. `limit` wallets
/// (1–100) from `offset`, how many there are in all, and, when `viewer` is given, which row is theirs.
pub async fn leaderboard_page(limit: i64, offset: i64, viewer: Option<&str>) -> Result<Value> {
    let (limit, offset) = (limit.clamp(1, 100), offset.max(0));
    let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(&format!(
        "select w.wallet, w.credited, {WALLET_ACCOUNT} from points_wallets w where w.credited > 0 order by w.credited desc, w.updated_at, w.wallet limit $1 offset $2"
    ))
    .bind(limit)
    .bind(offset)
    .fetch_all(db())
    .await?;
    let total: i64 = sqlx::query_scalar("select count(*) from points_wallets where credited > 0").fetch_one(db()).await?;
    let accounts: Vec<String> = rows.iter().filter_map(|r| r.2.clone()).collect();
    let names: std::collections::HashMap<String, String> = crate::agentid::names_of(&accounts).await?.into_iter().map(|(a, n)| (a.to_lowercase(), n)).collect();
    let members: i64 = sqlx::query_scalar("select count(*) from points_members").fetch_one(db()).await?;
    let me = viewer.map(str::to_lowercase);
    let short = |w: &str| format!("{}…{}", &w[..6.min(w.len())], &w[w.len().saturating_sub(4)..]);
    Ok(json!({
        "onChain": true,
        "members": members,
        "total": total,
        "offset": offset,
        "limit": limit,
        "top": rows.into_iter().enumerate().map(|(i, (w, p, a))| json!({
            "rank": offset + i as i64 + 1,
            "name": a.as_ref().and_then(|a| names.get(a).cloned()).unwrap_or_else(|| short(&w)),
            "points": p,
            "you": me.is_some() && (a.as_deref() == me.as_deref() || Some(w.as_str()) == me.as_deref()),
        })).collect::<Vec<_>>(),
    }))
}

/// Where an account stands on the on-chain leaderboard (its Agent ID wallet's credited points), or
/// None until that wallet has points on chain.
pub async fn onchain_rank(account: &str) -> Result<Option<i64>> {
    let Some(wallet) = crate::points_chain::wallet_for(account).await? else { return Ok(None) };
    let mine: i64 = sqlx::query_scalar("select credited from points_wallets where wallet = $1").bind(&wallet).fetch_optional(db()).await?.unwrap_or(0);
    if mine <= 0 {
        return Ok(None);
    }
    Ok(Some(sqlx::query_scalar("select count(*) + 1 from points_wallets where credited > $1").bind(mine).fetch_one(db()).await?))
}

