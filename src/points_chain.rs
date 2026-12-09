//! Bringing Orvyn Points on chain (OrvynPoints on BNB Chain), and spending them.
//!
//! Every few hours Orvyn takes each account's total (`points_ledger`) and puts it on the wallet that
//! holds the person's Binance Agent ID (.ai): only that wallet claims and redeems. People without one
//! keep earning; their points go on chain once they link one.
//! Orvyn builds a Merkle tree of the cumulative totals, and the operator posts its root. Wallets claim
//! with their proof (their own transaction), and once a day the operator pushes totals for wallets
//! that haven't claimed for a while. Both carry cumulative totals, so the contract never credits
//! twice. Rewards are read from the contract; perk and merch redemptions are orders Orvyn delivers.

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use alloy::primitives::{keccak256, Address, B256, U256};
use alloy::sol_types::{SolCall, SolValue};
use serde_json::{json, Value};

use crate::db::db;
use crate::error::{Error, Result};
use crate::evm;
use crate::points::{contract, IOrvynPoints};

/// A new root at most this often (and only if a total changed).
const EPOCH_EVERY_HOURS: i64 = 3;
/// Wallets that haven't claimed a root this old get it pushed.
const PUSH_AFTER_DAYS: i64 = 3;
const PUSH_BATCH: i64 = 150;

// ---------- the Merkle tree (OpenZeppelin StandardMerkleTree leaves, sorted pairs) ----------

pub fn leaf(wallet: Address, total: U256) -> B256 {
    keccak256(keccak256((wallet, total).abi_encode()))
}

fn pair(a: B256, b: B256) -> B256 {
    let (x, y) = if a < b { (a, b) } else { (b, a) };
    keccak256([x.as_slice(), y.as_slice()].concat())
}

/// The root, and each leaf's proof (in the order given).
pub fn tree(leaves: &[B256]) -> (B256, Vec<Vec<B256>>) {
    if leaves.is_empty() {
        return (B256::ZERO, vec![]);
    }
    let mut proofs: Vec<Vec<B256>> = vec![vec![]; leaves.len()];
    // where each original leaf is on the current level
    let mut pos: Vec<usize> = (0..leaves.len()).collect();
    let mut level: Vec<B256> = leaves.to_vec();
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        for i in (0..level.len()).step_by(2) {
            next.push(if i + 1 < level.len() { pair(level[i], level[i + 1]) } else { level[i] });
        }
        for (k, p) in pos.iter_mut().enumerate() {
            let sib = *p ^ 1;
            if sib < level.len() {
                proofs[k].push(level[sib]);
            }
            *p /= 2;
        }
        level = next;
    }
    (level[0], proofs)
}

pub fn verify(root: B256, leaf: B256, proof: &[B256]) -> bool {
    proof.iter().fold(leaf, |h, p| pair(h, *p)) == root
}

// ---------- allocation ----------

/// The wallet an account's points go to on chain.
pub async fn wallet_for(account: &str) -> Result<Option<String>> {
    // Only the wallet holding the person's Binance Agent ID (.ai) claims and redeems their points (and
    // their agent's). No Agent ID linked yet: the points wait, off chain, until there is one.
    Ok(sqlx::query_scalar::<_, String>("select lower(wallet) from agent_id_links where holder = $1 and label not like '%.eth' and label not like '%.bnb'").bind(format!("user:{account}")).fetch_optional(db()).await?)
}

/// Make a new epoch if it's time and something changed. Returns its number.
pub async fn allocate() -> Result<Option<i64>> {
    allocate_now(false).await
}

/// Make a new epoch if something changed; `force` skips the wait between epochs (a join, a restart).
pub async fn allocate_now(force: bool) -> Result<Option<i64>> {
    let last: Option<(i64, chrono::DateTime<chrono::Utc>)> = sqlx::query_as("select epoch, created_at from points_epochs order by epoch desc limit 1").fetch_optional(db()).await?;
    if !force && last.as_ref().is_some_and(|(_, at)| *at > chrono::Utc::now() - chrono::Duration::hours(EPOCH_EVERY_HOURS)) {
        return Ok(None);
    }
    let totals: Vec<(String, i64)> = sqlx::query_as("select account, sum(points)::bigint from points_ledger group by account having sum(points) > 0").fetch_all(db()).await?;
    let mut rows: Vec<(String, String, i64)> = vec![];
    for (account, total) in totals {
        if let Some(w) = wallet_for(&account).await? {
            rows.push((w, account, total));
        }
    }
    // one wallet, one total (two accounts can't share a wallet in practice; if they do, add up)
    rows.sort();
    let mut merged: Vec<(String, String, i64)> = vec![];
    for r in rows {
        match merged.last_mut() {
            Some(m) if m.0 == r.0 => m.2 += r.2,
            _ => merged.push(r),
        }
    }
    // nothing new since the last epoch: no new root
    if let Some((epoch, _)) = &last {
        let before: Vec<(String, i64)> = sqlx::query_as("select wallet, total from points_allocations where epoch = $1 order by wallet").bind(epoch).fetch_all(db()).await?;
        if before == merged.iter().map(|m| (m.0.clone(), m.2)).collect::<Vec<_>>() {
            return Ok(None);
        }
    }
    if merged.is_empty() {
        return Ok(None);
    }
    let leaves: Vec<B256> = merged.iter().map(|(w, _, t)| leaf(w.parse().unwrap_or(Address::ZERO), U256::from(*t as u64))).collect();
    let (root, proofs) = tree(&leaves);
    let epoch = last.map(|l| l.0 + 1).unwrap_or(1);
    let mut tx = db().begin().await?;
    sqlx::query("insert into points_epochs (epoch, root, wallets, total) values ($1, $2, $3, $4)")
        .bind(epoch)
        .bind(format!("{root:#x}"))
        .bind(merged.len() as i32)
        .bind(merged.iter().map(|m| m.2).sum::<i64>())
        .execute(&mut *tx)
        .await?;
    for ((w, a, t), p) in merged.iter().zip(proofs) {
        let proof: Vec<String> = p.iter().map(|h| format!("{h:#x}")).collect();
        sqlx::query("insert into points_allocations (epoch, wallet, account, total, proof) values ($1, $2, $3, $4, $5)").bind(epoch).bind(w).bind(a).bind(t).bind(&proof).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(Some(epoch))
}

fn operator_key() -> Option<String> {
    crate::env::env().orvyn_operator_private_key.clone()
}

/// Post the newest epoch's root, if it isn't on chain yet.
pub async fn post_root() -> Result<Option<String>> {
    let (Some(c), Some(key)) = (contract(), operator_key()) else { return Ok(None) };
    let row: Option<(i64, String)> = sqlx::query_as("select epoch, root from points_epochs where posted_at is null order by epoch desc limit 1").fetch_optional(db()).await?;
    let Some((epoch, root)) = row else { return Ok(None) };
    let root: B256 = root.parse().map_err(|_| Error::internal("bad root"))?;
    let data = IOrvynPoints::postRootCall { root_: root, epoch_: epoch as u64 }.abi_encode();
    match crate::wallets::send_from_key(&key, c, data.into(), U256::ZERO).await {
        Ok(h) => {
            let h = format!("{h:#x}");
            sqlx::query("update points_epochs set tx = $2, posted_at = now(), error = null where epoch = $1").bind(epoch).bind(&h).execute(db()).await?;
            // older epochs that never made it are superseded
            sqlx::query("update points_epochs set posted_at = now(), error = 'superseded' where epoch < $1 and posted_at is null").bind(epoch).execute(db()).await?;
            Ok(Some(h))
        }
        Err(e) => {
            sqlx::query("update points_epochs set error = $2 where epoch = $1").bind(epoch).bind(&e.message).execute(db()).await?;
            Err(e)
        }
    }
}

/// Push totals for wallets that haven't claimed a root posted a while ago (one batch a run).
pub async fn push_unclaimed() -> Result<usize> {
    let (Some(c), Some(key)) = (contract(), operator_key()) else { return Ok(0) };
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "select a.wallet, a.total from points_allocations a
         join points_epochs e on e.epoch = a.epoch and e.tx is not null
         left join points_wallets w on w.wallet = a.wallet
         where a.epoch = (select max(epoch) from points_epochs where tx is not null)
           and e.posted_at < now() - make_interval(days => $1)
           and a.total > coalesce(w.credited, 0)
         order by a.total desc limit $2",
    )
    .bind(PUSH_AFTER_DAYS as i32)
    .bind(PUSH_BATCH)
    .fetch_all(db())
    .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let accounts: Vec<Address> = rows.iter().filter_map(|r| r.0.parse().ok()).collect();
    let totals: Vec<U256> = rows.iter().map(|r| U256::from(r.1 as u64)).collect();
    let data = IOrvynPoints::pushCall { accounts, totals }.abi_encode();
    crate::wallets::send_from_key(&key, c, data.into(), U256::ZERO).await?;
    Ok(rows.len())
}

// ---------- a wallet's view ----------

/// What a wallet can claim now, and the call that claims it.
pub async fn claim_for(wallet: &str) -> Result<Value> {
    let wallet = wallet.trim().to_lowercase();
    if !evm::is_address(&wallet) {
        return Err(Error::invalid("wallet: a 0x address"));
    }
    let row: Option<(i64, i64, Vec<String>)> = sqlx::query_as(
        "select a.epoch, a.total, a.proof from points_allocations a join points_epochs e on e.epoch = a.epoch
         where a.wallet = $1 and e.tx is not null order by a.epoch desc limit 1",
    )
    .bind(&wallet)
    .fetch_optional(db())
    .await?;
    let (credited, redeemed): (i64, i64) = sqlx::query_as("select credited, redeemed from points_wallets where wallet = $1").bind(&wallet).fetch_optional(db()).await?.unwrap_or((0, 0));
    // everything earned by the accounts whose points go to this wallet (the person and their agent)
    let earned: i64 = sqlx::query_scalar(
        "select coalesce(sum(l.points), 0)::bigint from points_ledger l join agent_id_links k on k.holder = 'user:' || l.account
         where lower(k.wallet) = $1 and k.label not like '%.eth' and k.label not like '%.bnb'",
    )
    .bind(&wallet)
    .fetch_one(db())
    .await?;
    // claimed: on chain already; claimable: in a posted root, not yet on chain; waiting: for the next root
    let mut v = json!({ "wallet": wallet, "earned": earned, "claimed": credited, "credited": credited, "redeemed": redeemed, "balance": credited - redeemed, "claimable": 0, "waiting": (earned - credited).max(0) });
    let (Some(c), Some((epoch, total, proof))) = (contract(), row) else { return Ok(v) };
    v["epoch"] = json!(epoch);
    v["total"] = json!(total);
    v["claimable"] = json!((total - credited).max(0));
    v["waiting"] = json!((earned - total.max(credited)).max(0));
    if total > credited {
        let proof: Vec<B256> = proof.iter().filter_map(|p| p.parse().ok()).collect();
        let data = IOrvynPoints::claimCall { account: wallet.parse().map_err(|_| Error::invalid("wallet"))?, total: U256::from(total as u64), proof }.abi_encode();
        v["claim"] = crate::points::call_json(c, data, Some(&wallet));
    }
    Ok(v)
}

static REWARDS: LazyLock<Mutex<Option<(Instant, Value)>>> = LazyLock::new(Default::default);

/// The rewards on chain (cached a minute).
pub async fn rewards() -> Result<Value> {
    if let Some((at, v)) = REWARDS.lock().unwrap().clone() {
        if at.elapsed() < Duration::from_secs(60) {
            return Ok(v);
        }
    }
    let Some(c) = contract() else { return Ok(json!([])) };
    let p = IOrvynPoints::new(c, evm::bsc());
    let n: u64 = p.rewardCount().call().await.map_err(evm::rpc_error)?.try_into().unwrap_or(0);
    let mut out = vec![];
    for id in 0..n.min(100) {
        let r = p.reward(U256::from(id)).call().await.map_err(evm::rpc_error)?;
        let kind = ["perk", "merch", "token"].get(r.kind as usize).copied().unwrap_or("perk");
        let unlimited = r.supply == u64::MAX;
        out.push(json!({
            "id": id, "kind": kind, "active": r.active, "cost": r.cost, "supply": if unlimited { Value::Null } else { json!(r.supply) },
            "token": (r.token != Address::ZERO).then(|| format!("{:#x}", r.token)), "amount": r.amount.to_string(), "name": r.name,
        }));
    }
    let v = json!(out);
    *REWARDS.lock().unwrap() = Some((Instant::now(), v.clone()));
    Ok(v)
}

/// The call that redeems `units` of a reward, from `wallet`.
pub fn redeem_call(reward_id: u64, units: u64, wallet: Option<&str>) -> Result<Value> {
    let c = contract().ok_or_else(|| Error::unavailable("Orvyn Points isn't on chain yet."))?;
    if units == 0 || units > 1_000 {
        return Err(Error::invalid("units: 1 to 1000"));
    }
    Ok(crate::points::call_json(c, IOrvynPoints::redeemCall { rewardId: U256::from(reward_id), units }.abi_encode(), wallet))
}

/// Orders from these wallets.
pub async fn orders(wallets: &[String]) -> Result<Value> {
    let rows: Vec<(i64, String, i64, i64, i64, String, Option<String>, String, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("select order_id, wallet, reward_id, units, points, state, note, tx, created_at from points_orders where wallet = any($1) order by order_id desc limit 50").bind(wallets).fetch_all(db()).await?;
    Ok(json!(rows
        .into_iter()
        .map(|(id, w, r, u, p, s, n, tx, at)| json!({ "order": id, "wallet": w, "reward": r, "units": u, "points": p, "state": s, "note": n, "tx": tx, "at": crate::public::iso(at) }))
        .collect::<Vec<_>>()))
}
