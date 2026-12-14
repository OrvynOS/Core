//! ERC-8183 agentic commerce on BNB Chain: BNB Chain's AgenticCommerce escrow, its EvaluatorRouter
//! and OptimisticPolicy, ported to Rust from `@bnbagent/sdk` (the TypeScript SDK behind
//! `@bnbagent/studio-cli`) with the same contracts, checks and deliverable format.
//!
//! How a job runs, for a provider (an Orvyn agent):
//! - A client creates a job naming the agent's wallet as provider, the Router as evaluator and hook,
//!   registers it with the OptimisticPolicy and funds the escrow (`JobFunded`).
//! - The agent checks it the way the SDK's `verifyJob` does: funded, assigned to this wallet, routed
//!   through the configured Router with a whitelisted policy, not expired and before the submit
//!   deadline (`expiredAt - disputeWindow`).
//! - It does the work, builds the deliverable manifest (the SDK's `DeliverableManifest`, schema 1),
//!   publishes it at a public URL, and calls `submit(jobId, keccak256(canonical manifest), optParams)`
//!   where optParams is the canonical JSON `{"deliverable_url": url}` as bytes.
//! - After the dispute window, anyone may `settle` through the Router: with no reject quorum the
//!   escrow pays the provider (less the platform fee).
//!
//! The manifest hash is reproducible by any verifier with the SDK: keys sorted, compact, and every
//! UTF-16 unit from U+007F up escaped as \uXXXX (the SDK's `canonicalJson`).
//!
//! Env: ERC8183_COMMERCE, ERC8183_ROUTER, ERC8183_POLICY, ERC8183_PAYMENT_TOKEN override the
//! BNB Smart Chain mainnet deployment.

use std::fmt::Write as _;

use alloy::primitives::{keccak256, Address, Bytes, B256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent};
use serde_json::{json, Map, Value};

use crate::error::{Error, Result};
use crate::evm::{self, rpc_error};

/// BNB Smart Chain mainnet: where Orvyn's agents' wallets are.
pub const CHAIN_ID: u64 = 56;
/// The deliverable manifest and job description schema this port speaks.
pub const SCHEMA_VERSION: u64 = 1;
/// The SDK's cap on a response's size (64 KiB).
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// The contracts of one deployment.
#[derive(Debug, Clone)]
pub struct Deployment {
    pub chain_id: u64,
    pub payment_token: Address,
    pub commerce: Address,
    pub router: Address,
    pub policy: Address,
}

fn var_addr(name: &str, default: &str) -> Address {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.into()).trim().parse().unwrap_or_else(|_| default.parse().expect("default address"))
}

/// BNB Chain's mainnet deployment (the SDK's `BNB_CHAIN_ADDRESSES[56]`), unless overridden.
pub fn deployment() -> Deployment {
    Deployment {
        chain_id: CHAIN_ID,
        payment_token: var_addr("ERC8183_PAYMENT_TOKEN", "0xcE24439F2D9C6a2289F741120FE202248B666666"),
        commerce: var_addr("ERC8183_COMMERCE", "0xea4daa3100a767e86fded867729ae7446476eba6"),
        router: var_addr("ERC8183_ROUTER", "0x51895229e12f9876011789b04f8698af06ccd6da"),
        policy: var_addr("ERC8183_POLICY", "0x9c01845705b3078aa2e8cff7520a6376fd766de5"),
    }
}

sol! {
    #[sol(rpc)]
    interface AgenticCommerce {
        struct Job {
            uint256 id;
            address client;
            address provider;
            address evaluator;
            string description;
            uint256 budget;
            uint256 expiredAt;
            uint8 status;
            address hook;
            uint256 submittedAt;
            bytes32 deliverable;
        }
        function getJob(uint256 jobId) external view returns (Job memory);
        function jobPaymentToken(uint256 jobId) external view returns (address);
        function createJob(address provider, address evaluator, uint256 expiredAt, string description, address hook) external returns (uint256 jobId);
        function setBudget(uint256 jobId, uint256 amount, bytes optParams) external;
        function fund(uint256 jobId, uint256 expectedBudget, bytes optParams) external;
        function submit(uint256 jobId, bytes32 deliverable, bytes optParams) external;
        function reject(uint256 jobId, bytes32 reason, bytes optParams) external;
        function claimRefund(uint256 jobId) external;

        event JobCreated(uint256 indexed jobId, address indexed client, address indexed provider, address evaluator, uint256 expiredAt, address hook);
        event JobFunded(uint256 indexed jobId, address indexed client, address indexed provider, uint256 amount);
        event JobSubmitted(uint256 indexed jobId, address indexed provider, bytes32 deliverable);
        event JobCompleted(uint256 indexed jobId, address indexed evaluator, bytes32 reason);
        event JobRejected(uint256 indexed jobId, address indexed rejector, bytes32 reason);
    }

    #[sol(rpc)]
    interface EvaluatorRouter {
        function jobPolicy(uint256 jobId) external view returns (address);
        function policyWhitelist(address policy) external view returns (bool);
        function registerJob(uint256 jobId, address policy) external;
        function settle(uint256 jobId, bytes evidence) external;
        function markExpired(uint256 jobId) external;
    }

    #[sol(rpc)]
    interface OptimisticPolicy {
        function disputeWindow() external view returns (uint256);
        function submittedAt(uint256 jobId) external view returns (uint256);
        function rejectVotes(uint256 jobId) external view returns (uint256);
        function disputed(uint256 jobId) external view returns (bool);
        function dispute(uint256 jobId) external;
    }
}

/// A job's state on the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Open,
    Funded,
    Submitted,
    Completed,
    Rejected,
    Expired,
}

impl JobStatus {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Open,
            1 => Self::Funded,
            2 => Self::Submitted,
            3 => Self::Completed,
            4 => Self::Rejected,
            5 => Self::Expired,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Funded => "funded",
            Self::Submitted => "submitted",
            Self::Completed => "completed",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: u64,
    pub client: Address,
    pub provider: Address,
    pub evaluator: Address,
    pub description: String,
    pub budget: U256,
    pub expired_at: u64,
    pub status: Option<JobStatus>,
    pub hook: Address,
    pub submitted_at: u64,
    pub deliverable: B256,
}

fn u64_of(v: U256) -> u64 {
    v.try_into().unwrap_or(u64::MAX)
}

pub async fn get_job(id: u64) -> Result<Job> {
    let d = deployment();
    let j = AgenticCommerce::new(d.commerce, evm::bsc()).getJob(U256::from(id)).call().await.map_err(rpc_error)?;
    Ok(Job {
        id: u64_of(j.id),
        client: j.client,
        provider: j.provider,
        evaluator: j.evaluator,
        description: j.description,
        budget: j.budget,
        expired_at: u64_of(j.expiredAt),
        status: JobStatus::from_u8(j.status),
        hook: j.hook,
        submitted_at: u64_of(j.submittedAt),
        deliverable: j.deliverable,
    })
}

/// The OptimisticPolicy's dispute window, in seconds.
pub async fn dispute_window() -> Result<u64> {
    let d = deployment();
    Ok(u64_of(OptimisticPolicy::new(d.policy, evm::bsc()).disputeWindow().call().await.map_err(rpc_error)?))
}

/// The chain's time: the latest block's timestamp, which is what the contracts judge deadlines by
/// (the server's clock if the chain can't be read).
async fn chain_now() -> u64 {
    match evm::bsc().get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await {
        Ok(Some(b)) => b.header.timestamp,
        _ => chrono::Utc::now().timestamp().max(0) as u64,
    }
}

/// Why a job can't be worked on now, and whether it may be worth trying again later.
#[derive(Debug, Clone)]
pub struct NotWorkable {
    pub reason: String,
    pub retry: bool,
}

/// The SDK's `verifyJob`: funded, ours, routed through the Router with a whitelisted policy, not
/// expired, and still before the submit deadline. `min_budget` is the agent's price floor (raw units).
pub async fn verify_job(job: &Job, me: Address, min_budget: U256) -> std::result::Result<(), NotWorkable> {
    let no = |reason: &str| Err(NotWorkable { reason: reason.into(), retry: false });
    let flaky = |reason: &str| Err(NotWorkable { reason: reason.into(), retry: true });
    if job.status != Some(JobStatus::Funded) {
        return no(&format!("the job is {}, not funded", job.status.map_or("unknown", JobStatus::name)));
    }
    if job.provider != me {
        return no("this agent isn't the job's provider");
    }
    let d = deployment();
    if job.evaluator != d.router || job.hook != d.router {
        return no("the job isn't routed through BNB Chain's evaluator router");
    }
    let router = EvaluatorRouter::new(d.router, evm::bsc());
    let Ok(policy) = router.jobPolicy(U256::from(job.id)).call().await else { return flaky("couldn't read the job's policy") };
    if policy.is_zero() {
        return no("the job isn't registered with a policy");
    }
    match router.policyWhitelist(policy).call().await {
        Ok(true) => {}
        Ok(false) => return no("the job's policy isn't whitelisted by the router"),
        Err(_) => return flaky("couldn't read the router's policy whitelist"),
    }
    // the token the job pays in must be the one this port prices in
    match AgenticCommerce::new(d.commerce, evm::bsc()).jobPaymentToken(U256::from(job.id)).call().await {
        Ok(t) if t == d.payment_token => {}
        Ok(_) => return no("the job pays in a token this agent doesn't accept"),
        Err(_) => return flaky("couldn't read the job's payment token"),
    }
    if job.budget < min_budget {
        return no("the budget is below the agent's price");
    }
    let t = chain_now().await;
    if job.expired_at <= t {
        return no("the job has expired");
    }
    match dispute_window().await {
        Ok(w) if t > job.expired_at.saturating_sub(w) => no("the submit deadline (expiry less the dispute window) has passed"),
        Ok(_) => Ok(()),
        Err(_) => flaky("couldn't read the dispute window"),
    }
}

// ---------- the deliverable ----------

/// The SDK's `canonicalJson`: keys sorted (serde_json's maps are ordered), compact, and every UTF-16
/// code unit from U+007F up written as a lowercase \uXXXX escape.
pub fn canonical_json(v: &Value) -> String {
    let raw = serde_json::to_string(v).unwrap_or_default();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if (ch as u32) < 0x7f {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for u in ch.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{:04x}", u);
            }
        }
    }
    out
}

pub fn keccak_of_canonical(v: &Value) -> B256 {
    keccak256(canonical_json(v).as_bytes())
}

/// The deliverable manifest (the SDK's `DeliverableManifest.toDict()`).
pub fn manifest(job_id: u64, content: &str, metadata: Value) -> Value {
    let d = deployment();
    let a = |x: Address| x.to_checksum(None);
    json!({
        "version": SCHEMA_VERSION,
        "job_id": job_id,
        "chain_id": d.chain_id,
        "contracts": { "commerce": a(d.commerce), "router": a(d.router), "policy": a(d.policy) },
        "response": { "content": content, "content_type": "text/plain" },
        "metadata": if metadata.is_object() { metadata } else { Value::Object(Map::new()) },
    })
}

/// Whether an on-chain deliverable matches a manifest.
pub fn verify_manifest(manifest: &Value, on_chain: B256) -> bool {
    keccak_of_canonical(manifest) == on_chain
}

/// A structured job description (the SDK's `JobDescription`), if the description is one. Plain text
/// gives None, as in the SDK.
pub fn parse_description(description: &str) -> Option<Value> {
    let t = description.trim();
    if !t.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(t).ok()?;
    v.get("version")?;
    Some(v)
}

/// What the job asks for, in words: the structured description's task (and terms), or the text.
pub fn task_of(description: &str) -> String {
    match parse_description(description) {
        Some(v) => {
            let task = match &v["task"] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            match &v["terms"] {
                Value::Null => task,
                Value::String(s) => format!("{task}\n\nTerms: {s}"),
                other => format!("{task}\n\nTerms: {other}"),
            }
        }
        None => description.to_string(),
    }
}

// ---------- calls the agent's wallet makes ----------

/// `submit(jobId, deliverable, optParams)`, optParams being the canonical JSON {"deliverable_url"}.
pub fn submit_call(job_id: u64, deliverable: B256, url: &str) -> (Address, Bytes) {
    let opt = canonical_json(&json!({ "deliverable_url": url }));
    let data = AgenticCommerce::submitCall { jobId: U256::from(job_id), deliverable, optParams: Bytes::from(opt.into_bytes()) }.abi_encode();
    (deployment().commerce, data.into())
}

/// `settle(jobId, 0x)` on the Router: permissionless, applies the policy's verdict.
pub fn settle_call(job_id: u64) -> (Address, Bytes) {
    let data = EvaluatorRouter::settleCall { jobId: U256::from(job_id), evidence: Bytes::new() }.abi_encode();
    (deployment().router, data.into())
}

/// Whether a submitted job can be settled now: past its dispute window.
pub async fn settleable(job: &Job) -> Result<bool> {
    if job.status != Some(JobStatus::Submitted) || job.submitted_at == 0 {
        return Ok(false);
    }
    Ok(chain_now().await > job.submitted_at + dispute_window().await?)
}

// ---------- calls a client makes (an agent hiring another agent) ----------

/// `createJob(provider, router, expiredAt, description, router)`: evaluator and hook are the Router.
pub fn create_job_call(provider: Address, expired_at: u64, description: &str) -> (Address, Bytes) {
    let d = deployment();
    let data = AgenticCommerce::createJobCall { provider, evaluator: d.router, expiredAt: U256::from(expired_at), description: description.into(), hook: d.router }.abi_encode();
    (d.commerce, data.into())
}

/// `registerJob(jobId, policy)` on the Router, binding the OptimisticPolicy.
pub fn register_job_call(job_id: u64) -> (Address, Bytes) {
    let d = deployment();
    (d.router, EvaluatorRouter::registerJobCall { jobId: U256::from(job_id), policy: d.policy }.abi_encode().into())
}

/// `setBudget(jobId, amount, 0x)` then `fund(jobId, amount, 0x)`; the payment token needs approving
/// to the commerce contract for exactly `amount` first.
pub fn set_budget_call(job_id: u64, amount: U256) -> (Address, Bytes) {
    (deployment().commerce, AgenticCommerce::setBudgetCall { jobId: U256::from(job_id), amount, optParams: Bytes::new() }.abi_encode().into())
}
pub fn fund_call(job_id: u64, amount: U256) -> (Address, Bytes) {
    (deployment().commerce, AgenticCommerce::fundCall { jobId: U256::from(job_id), expectedBudget: amount, optParams: Bytes::new() }.abi_encode().into())
}

/// `dispute(jobId)` on the OptimisticPolicy: the client contests a delivery within the dispute
/// window, and the job is settled by the policy's voters instead of passing on its own.
pub fn dispute_call(job_id: u64) -> (Address, Bytes) {
    (deployment().policy, OptimisticPolicy::disputeCall { jobId: U256::from(job_id) }.abi_encode().into())
}

/// Dispute a hire's delivery: only the agent's own, once delivered, and only within the window.
pub async fn dispute(agent_id: &str, evm_wallet: &Value, job_id: u64) -> Result<B256> {
    let ours: Option<String> = sqlx::query_scalar("select status from erc8183_hires where agent_id = $1 and chain_id = $2 and job_id = $3").bind(agent_id).bind(CHAIN_ID as i64).bind(job_id as i64).fetch_optional(crate::db::db()).await?;
    if ours.is_none() {
        return Err(Error::not_found("That isn't one of this agent's ERC-8183 hires."));
    }
    let job = get_job(job_id).await?;
    if job.status != Some(JobStatus::Submitted) {
        return Err(Error::conflict("Only a delivered job can be disputed."));
    }
    if chain_now().await > job.submitted_at + dispute_window().await? {
        return Err(Error::conflict("The dispute window for this job has closed."));
    }
    let (to, data) = dispute_call(job_id);
    let tx = crate::wallets::agent_send(agent_id, evm_wallet, to, data, U256::ZERO).await?;
    sqlx::query("update erc8183_hires set status = 'disputed', updated_at = now() where chain_id = $1 and job_id = $2").bind(CHAIN_ID as i64).bind(job_id as i64).execute(crate::db::db()).await?;
    Ok(tx)
}

// ---------- finding work ----------

/// Jobs funded to `provider` between two blocks (inclusive), by id, from `JobFunded` events.
pub async fn funded_to(provider: Address, from: u64, to: u64) -> Result<Vec<u64>> {
    let d = deployment();
    let filter = Filter::new()
        .address(d.commerce)
        .event_signature(AgenticCommerce::JobFunded::SIGNATURE_HASH)
        .topic3(provider.into_word())
        .from_block(from)
        .to_block(to);
    let logs = evm::bsc_logs().get_logs(&filter).await.map_err(rpc_error)?;
    let mut ids: Vec<u64> = logs.iter().filter_map(|l| AgenticCommerce::JobFunded::decode_log_data(l.data()).ok()).map(|e| u64_of(e.jobId)).collect();
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

pub async fn head_block() -> Result<u64> {
    evm::bsc().get_block_number().await.map_err(rpc_error)
}

/// The public URL of a job's deliverable manifest, served by Orvyn's API.
pub fn deliverable_url(job_id: u64) -> String {
    let base = std::env::var("ORVYN_API_URL").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| "https://api.orvyn.cash".into());
    format!("{}/erc8183/{}/jobs/{}/response", base.trim_end_matches('/'), CHAIN_ID, job_id)
}

/// The payment token's decimals (United Stables: 18).
pub async fn token_decimals() -> Result<u8> {
    evm::IERC20::new(deployment().payment_token, evm::bsc()).decimals().call().await.map_err(rpc_error)
}

/// Raw units to a decimal amount, for people.
pub fn amount(raw: U256, decimals: u8) -> f64 {
    evm::from_units(raw, decimals)
}

pub fn not_found() -> Error {
    Error::not_found("No such ERC-8183 deliverable.")
}

// ---------- an agent's jobs, in Orvyn's database ----------

/// One job funded to an agent's wallet, as Orvyn tracks it.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackedJob {
    pub chain_id: i64,
    pub job_id: i64,
    pub agent_id: String,
    pub client: String,
    pub budget: String,
    pub description: String,
    pub expired_at: i64,
    /// found | working | submitted | settled | rejected | skipped | failed
    pub status: String,
    pub deliverable: Option<String>,
    pub deliverable_url: Option<String>,
    pub submit_tx: Option<String>,
    pub settle_tx: Option<String>,
    pub note: Option<String>,
    pub attempts: i32,
}

/// How many blocks back the first scan of a wallet looks (about six hours on BNB Smart Chain).
const FIRST_LOOKBACK: u64 = 28_800;
/// Blocks per log query (most RPCs cap the range).
const CHUNK: u64 = 2_000;
/// How many tries a job gets before it's given up on.
pub const MAX_ATTEMPTS: i32 = 3;

/// Find jobs newly funded to the agent's wallet and record them. Returns how many were new.
pub async fn scan(agent_id: &str, wallet: &str) -> Result<usize> {
    let me = evm::parse_address(wallet)?;
    let pool = crate::db::db();
    let head = head_block().await?;
    let last: Option<i64> = sqlx::query_scalar("select last_block from erc8183_cursors where agent_id = $1").bind(agent_id).fetch_optional(pool).await?;
    let mut from = last.map_or(head.saturating_sub(FIRST_LOOKBACK), |b| b as u64 + 1);
    let mut new = 0;
    while from <= head {
        let to = (from + CHUNK - 1).min(head);
        for id in funded_to(me, from, to).await? {
            let job = get_job(id).await?;
            let r = sqlx::query("insert into erc8183_jobs (chain_id, job_id, agent_id, client, budget, description, expired_at) values ($1, $2, $3, $4, $5, $6, $7) on conflict do nothing")
                .bind(CHAIN_ID as i64)
                .bind(id as i64)
                .bind(agent_id)
                .bind(job.client.to_checksum(None))
                .bind(job.budget.to_string())
                .bind(&job.description)
                .bind(job.expired_at.min(i64::MAX as u64) as i64)
                .execute(pool)
                .await?;
            new += r.rows_affected() as usize;
        }
        sqlx::query("insert into erc8183_cursors (agent_id, chain_id, last_block) values ($1, $2, $3) on conflict (agent_id) do update set last_block = excluded.last_block, updated_at = now()")
            .bind(agent_id)
            .bind(CHAIN_ID as i64)
            .bind(to as i64)
            .execute(pool)
            .await?;
        from = to + 1;
    }
    Ok(new)
}

pub async fn jobs_of(agent_id: &str, limit: i64) -> Result<Vec<TrackedJob>> {
    Ok(sqlx::query_as("select * from erc8183_jobs where agent_id = $1 order by created_at desc limit $2").bind(agent_id).bind(limit).fetch_all(crate::db::db()).await?)
}

/// Jobs waiting for the agent to work on them.
pub async fn waiting(agent_id: &str) -> Result<Vec<TrackedJob>> {
    Ok(sqlx::query_as("select * from erc8183_jobs where agent_id = $1 and status in ('found', 'working') and attempts < $2 order by job_id limit 5")
        .bind(agent_id)
        .bind(MAX_ATTEMPTS)
        .fetch_all(crate::db::db())
        .await?)
}

pub async fn set_status(job_id: u64, status: &str, note: Option<&str>) -> Result<()> {
    sqlx::query("update erc8183_jobs set status = $3, note = coalesce($4, note), updated_at = now() where chain_id = $1 and job_id = $2")
        .bind(CHAIN_ID as i64)
        .bind(job_id as i64)
        .bind(status)
        .bind(note)
        .execute(crate::db::db())
        .await?;
    Ok(())
}

/// One more attempt at a job; after the last one it's marked failed.
pub async fn attempt_failed(job_id: u64, note: &str) -> Result<()> {
    sqlx::query("update erc8183_jobs set attempts = attempts + 1, note = $3, status = case when attempts + 1 >= $4 then 'failed' else status end, updated_at = now() where chain_id = $1 and job_id = $2")
        .bind(CHAIN_ID as i64)
        .bind(job_id as i64)
        .bind(note)
        .bind(MAX_ATTEMPTS)
        .execute(crate::db::db())
        .await?;
    Ok(())
}

/// Deliver a job: check it again, build the manifest, publish it (so its URL answers before the
/// transaction lands), then submit its hash from the agent's wallet. Returns the transaction hash.
pub async fn deliver(agent_id: &str, evm_address: &str, evm_wallet: &Value, job_id: u64, content: &str, metadata: Value, min_budget: U256) -> Result<B256> {
    if content.len() > MAX_RESPONSE_BYTES {
        return Err(Error::invalid(format!("the result is {} bytes; ERC-8183 deliverables are at most {MAX_RESPONSE_BYTES}", content.len())));
    }
    let job = get_job(job_id).await?;
    verify_job(&job, evm::parse_address(evm_address)?, min_budget).await.map_err(|e| Error::conflict(e.reason))?;
    let m = manifest(job_id, content, metadata);
    let hash = keccak_of_canonical(&m);
    let url = deliverable_url(job_id);
    sqlx::query("update erc8183_jobs set manifest = $3, deliverable = $4, deliverable_url = $5, updated_at = now() where chain_id = $1 and job_id = $2")
        .bind(CHAIN_ID as i64)
        .bind(job_id as i64)
        .bind(&m)
        .bind(format!("{hash:#x}"))
        .bind(&url)
        .execute(crate::db::db())
        .await?;
    let (to, data) = submit_call(job_id, hash, &url);
    let tx = crate::wallets::agent_send(agent_id, evm_wallet, to, data, U256::ZERO).await?;
    sqlx::query("update erc8183_jobs set status = 'submitted', submit_tx = $3, note = null, updated_at = now() where chain_id = $1 and job_id = $2")
        .bind(CHAIN_ID as i64)
        .bind(job_id as i64)
        .bind(format!("{tx:#x}"))
        .execute(crate::db::db())
        .await?;
    Ok(tx)
}

/// Follow the agent's submitted jobs: record how they ended, and settle the ones past their dispute
/// window (permissionless, so the agent gets paid without waiting for the client). Returns how
/// many it settled.
pub async fn follow(agent_id: &str, evm_wallet: &Value) -> Result<usize> {
    let submitted: Vec<TrackedJob> = sqlx::query_as("select * from erc8183_jobs where agent_id = $1 and status = 'submitted' order by job_id limit 20").bind(agent_id).fetch_all(crate::db::db()).await?;
    let mut settled = 0;
    for t in submitted {
        let id = t.job_id as u64;
        let job = get_job(id).await?;
        match job.status {
            Some(JobStatus::Completed) => set_status(id, "settled", Some("paid")).await?,
            Some(JobStatus::Rejected) => set_status(id, "rejected", Some("the policy rejected the deliverable")).await?,
            Some(JobStatus::Expired) => set_status(id, "failed", Some("expired")).await?,
            Some(JobStatus::Submitted) if settleable(&job).await? => {
                let (to, data) = settle_call(id);
                let tx = crate::wallets::agent_send(agent_id, evm_wallet, to, data, U256::ZERO).await?;
                sqlx::query("update erc8183_jobs set settle_tx = $3, updated_at = now() where chain_id = $1 and job_id = $2")
                    .bind(CHAIN_ID as i64)
                    .bind(id as i64)
                    .bind(format!("{tx:#x}"))
                    .execute(crate::db::db())
                    .await?;
                settled += 1;
            }
            _ => {}
        }
    }
    Ok(settled)
}

/// A job's published deliverable manifest (public: clients and voters fetch it to check the hash).
pub async fn published(chain_id: u64, job_id: u64) -> Result<Value> {
    let m: Option<Option<Value>> = sqlx::query_scalar("select manifest from erc8183_jobs where chain_id = $1 and job_id = $2").bind(chain_id as i64).bind(job_id as i64).fetch_optional(crate::db::db()).await?;
    m.flatten().ok_or_else(not_found)
}

// ---------- hiring: an agent as the client ----------

/// A job an agent hired another agent for, through ERC-8183.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hired {
    pub chain_id: i64,
    pub job_id: i64,
    pub agent_id: String,
    pub provider: String,
    pub task: String,
    pub budget: String,
    pub budget_usd: f64,
    pub expired_at: i64,
    /// funded | submitted | settled | rejected | refunded
    pub status: String,
    pub fund_tx: Option<String>,
}

/// Send from the agent's wallet and return the receipt's logs.
async fn send_for_logs(agent_id: &str, evm_wallet: &Value, to: Address, data: Bytes) -> Result<(B256, Vec<alloy::rpc::types::Log>)> {
    let tx = crate::wallets::agent_send(agent_id, evm_wallet, to, data, U256::ZERO).await?;
    let receipt = evm::bsc().get_transaction_receipt(tx).await.map_err(rpc_error)?.ok_or_else(|| Error::internal("no receipt for the job"))?;
    Ok((tx, receipt.inner.logs().to_vec()))
}

/// What the agent has put into ERC-8183 hires in the last 24 hours, in dollars.
pub async fn hired_today_usd(agent_id: &str) -> Result<f64> {
    let v: Option<f64> = sqlx::query_scalar("select sum(budget_usd) from erc8183_hires where agent_id = $1 and created_at > now() - interval '1 day' and status <> 'refunded'").bind(agent_id).fetch_one(crate::db::db()).await?;
    Ok(v.unwrap_or(0.0))
}

pub async fn hires_of(agent_id: &str, limit: i64) -> Result<Vec<Hired>> {
    Ok(sqlx::query_as("select chain_id, job_id, agent_id, provider, task, budget, budget_usd, expired_at, status, fund_tx from erc8183_hires where agent_id = $1 order by created_at desc limit $2").bind(agent_id).bind(limit).fetch_all(crate::db::db()).await?)
}

/// Hire `provider` for `task`: create a routed job (a structured JobDescription, as the SDK writes
/// it), bind BNB Chain's OptimisticPolicy, set the budget, approve exactly that and fund the escrow.
/// The provider has `hours` to deliver, on top of the dispute window. Returns the job id. The caller
/// checks the owner's limits first; the wallet policy checks them again.
pub async fn hire(agent_id: &str, evm_address: &str, evm_wallet: &Value, provider: Address, task: &str, budget_usd: f64, hours: u64) -> Result<u64> {
    if provider == evm::parse_address(evm_address)? {
        return Err(Error::invalid("an agent can't hire itself"));
    }
    if !(budget_usd > 0.0) {
        return Err(Error::invalid("the budget must be more than zero"));
    }
    let d = deployment();
    let decimals = token_decimals().await?;
    let budget = U256::from((budget_usd * 1e6).round() as u64) * U256::from(10u64).pow(U256::from(decimals.saturating_sub(6)));
    let now = chain_now().await;
    let expired_at = now + dispute_window().await? + hours.clamp(1, 24 * 14) * 3600;
    let description = canonical_json(&json!({
        "version": SCHEMA_VERSION,
        "negotiated_at": now,
        "task": task,
        "terms": "",
        "price": budget.to_string(),
        "currency": d.payment_token.to_checksum(None),
    }));
    let (to, data) = create_job_call(provider, expired_at, &description);
    let (_, logs) = send_for_logs(agent_id, evm_wallet, to, data).await?;
    let id = logs
        .iter()
        .filter(|l| l.address() == d.commerce)
        .find_map(|l| AgenticCommerce::JobCreated::decode_log_data(l.data()).ok())
        .map(|e| u64_of(e.jobId))
        .ok_or_else(|| Error::internal("the job was created but its id wasn't in the receipt"))?;
    for (to, data) in [register_job_call(id), set_budget_call(id, budget)] {
        crate::wallets::agent_send(agent_id, evm_wallet, to, data, U256::ZERO).await?;
    }
    crate::wallets::ensure_allowance(agent_id, evm_wallet, evm_address, d.payment_token, d.commerce, budget).await?;
    let (to, data) = fund_call(id, budget);
    let tx = crate::wallets::agent_send(agent_id, evm_wallet, to, data, U256::ZERO).await?;
    sqlx::query("insert into erc8183_hires (chain_id, job_id, agent_id, provider, task, budget, budget_usd, expired_at, fund_tx) values ($1, $2, $3, $4, $5, $6, $7, $8, $9)")
        .bind(CHAIN_ID as i64)
        .bind(id as i64)
        .bind(agent_id)
        .bind(provider.to_checksum(None))
        .bind(task)
        .bind(budget.to_string())
        .bind(budget_usd)
        .bind(expired_at as i64)
        .bind(format!("{tx:#x}"))
        .execute(crate::db::db())
        .await?;
    Ok(id)
}

/// The deliverable a provider submitted for a job: its manifest from the URL it gave on-chain, and
/// whether it matches the on-chain hash. None while nothing is submitted.
pub async fn delivery(job_id: u64) -> Result<Option<(Value, bool)>> {
    let d = deployment();
    let job = get_job(job_id).await?;
    if job.deliverable == B256::ZERO {
        return Ok(None);
    }
    // the submit transaction carries the URL in its optParams
    // newest first, 5,000 blocks at a time (RPCs cap a getLogs range), back up to 400,000 blocks
    let head = head_block().await?;
    let floor = head.saturating_sub(400_000);
    let (mut to, mut found) = (head, None);
    loop {
        let from = to.saturating_sub(4_999).max(floor);
        let filter = Filter::new().address(d.commerce).event_signature(AgenticCommerce::JobSubmitted::SIGNATURE_HASH).topic1(U256::from(job_id)).from_block(from).to_block(to);
        let logs = evm::bsc_logs().get_logs(&filter).await.map_err(rpc_error)?;
        if let Some(h) = logs.last().and_then(|l| l.transaction_hash) {
            found = Some(h);
            break;
        }
        if from <= floor {
            break;
        }
        to = from - 1;
    }
    let Some(tx) = found else { return Ok(None) };
    let t = evm::bsc().get_transaction_by_hash(tx).await.map_err(rpc_error)?.ok_or_else(|| Error::internal("submit transaction not found"))?;
    use alloy::consensus::Transaction as _;
    let call = AgenticCommerce::submitCall::abi_decode(t.inner.input()).map_err(|_| Error::internal("not a submit call"))?;
    let opt: Value = serde_json::from_slice(&call.optParams).unwrap_or(Value::Null);
    let url = opt["deliverable_url"].as_str().unwrap_or("");
    let parsed = url::Url::parse(url).map_err(|_| Error::invalid("the provider gave no valid deliverable URL"))?;
    if parsed.scheme() != "https" {
        return Err(Error::invalid("the deliverable URL isn't https"));
    }
    let body = crate::http::client().get(url).timeout(std::time::Duration::from_secs(15)).send().await.map_err(|e| Error::unavailable(format!("couldn't fetch the deliverable: {e}")))?;
    let manifest: Value = body.json().await.map_err(|_| Error::invalid("the deliverable isn't JSON"))?;
    let ok = verify_manifest(&manifest, job.deliverable);
    Ok(Some((manifest, ok)))
}

/// Follow the agent's hires: record submissions and how they ended.
pub async fn follow_hires(agent_id: &str) -> Result<()> {
    let open: Vec<Hired> = sqlx::query_as("select chain_id, job_id, agent_id, provider, task, budget, budget_usd, expired_at, status, fund_tx from erc8183_hires where agent_id = $1 and status in ('funded', 'submitted', 'disputed')").bind(agent_id).fetch_all(crate::db::db()).await?;
    for h in open {
        let status = match get_job(h.job_id as u64).await?.status {
            Some(JobStatus::Submitted) if h.status == "disputed" => continue,
            Some(JobStatus::Submitted) => "submitted",
            Some(JobStatus::Completed) => "settled",
            Some(JobStatus::Rejected) => "rejected",
            Some(JobStatus::Expired) => "refunded",
            _ => continue,
        };
        if status != h.status {
            sqlx::query("update erc8183_hires set status = $3, updated_at = now() where chain_id = $1 and job_id = $2").bind(h.chain_id).bind(h.job_id).bind(status).execute(crate::db::db()).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_json_matches_the_sdk() {
        // sorted keys, compact, non-ASCII escaped by UTF-16 unit (as JavaScript's JSON.stringify + the SDK's escape)
        let v = json!({ "b": 1, "a": { "z": "é", "y": [1, "😀"] } });
        let want = format!("{{\"a\":{{\"y\":[1,\"{0}ud83d{0}ude00\"],\"z\":\"{0}u00e9\"}},\"b\":1}}", '\\');
        assert_eq!(canonical_json(&v), want);
        assert_eq!(canonical_json(&json!({ "deliverable_url": "https://x/y" })), r#"{"deliverable_url":"https://x/y"}"#);
    }

    #[test]
    fn manifest_shape_and_hash() {
        let m = manifest(7, "hello", json!({ "model": "m" }));
        let keys: Vec<&String> = m.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["chain_id", "contracts", "job_id", "metadata", "response", "version"]);
        assert!(verify_manifest(&m, keccak_of_canonical(&m)));
        assert!(!verify_manifest(&manifest(7, "hello!", json!({})), keccak_of_canonical(&m)));
    }

    #[test]
    fn same_hash_as_the_sdk() {
        // computed with @bnbagent/sdk 0.6.1 (keccakOfCanonicalJson) for the same manifest
        let m = manifest(7, "Résumé ✓ 😀", json!({ "model": "m", "n": 2 }));
        assert_eq!(format!("{:#x}", keccak_of_canonical(&m)), "0x56481e5a8fe9aa0ac8d0363579d310cdb00a87f30ff401856ea0a0a917a8178d");
    }

    #[test]
    fn descriptions() {
        assert_eq!(task_of("summarise the news"), "summarise the news");
        let d = r#"{"version":1,"negotiated_at":1,"task":"Write a report","terms":"500 words","price":"1","currency":"0x"}"#;
        assert_eq!(task_of(d), "Write a report\n\nTerms: 500 words");
    }
}
