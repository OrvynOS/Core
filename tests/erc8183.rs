//! ERC-8183 end to end, against BNB Chain's real AgenticCommerce, Router and OptimisticPolicy on a
//! local copy of BNB Smart Chain (nothing real is sent). A client hires an Orvyn agent: the agent
//! finds the funded job, checks it, delivers through its wallet rules, and after the dispute window
//! settles it and is paid. Ignored by default. With Foundry:
//!   ANVIL=/path/to/anvil cargo test -p orvyn-core --test erc8183 -- --ignored --nocapture
mod support;

use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent};
use orvyn_core::erc8183::{self as e, AgenticCommerce, EvaluatorRouter, JobStatus};
use serde_json::{json, Value};

sol! {
    interface Token {
        function approve(address spender, uint256 amount) returns (bool);
        function transfer(address to, uint256 amount) returns (bool);
        function balanceOf(address owner) view returns (uint256);
        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

struct Anvil(std::process::Child);
impl Drop for Anvil {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
#[ignore = "needs Foundry (anvil) and a BNB Chain RPC to copy"]
async fn an_agent_is_hired_delivers_and_is_paid() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let rpc = format!("http://127.0.0.1:{port}");
    let fork = std::env::var("BSC_FORK_URL").unwrap_or_else(|_| "https://bsc-dataseed.bnbchain.org".into());
    let _anvil = Anvil(
        std::process::Command::new(std::env::var("ANVIL").unwrap_or_else(|_| "anvil".into()))
            .args(["--port", &port.to_string(), "--chain-id", "56", "--fork-url", &fork, "--silent"])
            .spawn()
            .expect("anvil (install Foundry, or set ANVIL)"),
    );
    let p = ProviderBuilder::new().connect_http(rpc.parse().unwrap());
    for _ in 0..150 {
        if p.get_chain_id().await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let send = |from: Address, to: Address, data: Vec<u8>| {
        let p = p.clone();
        async move {
            let hash: String = p.raw_request("eth_sendTransaction".into(), (json!({ "from": from, "to": to, "data": format!("0x{}", hex::encode(data)), "gas": "0x7a1200" }),)).await.unwrap();
            for _ in 0..100 {
                let r: Value = p.raw_request("eth_getTransactionReceipt".into(), (hash.clone(),)).await.unwrap();
                if !r.is_null() {
                    assert_eq!(r["status"], "0x1", "reverted: {to} {r}");
                    return r;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            panic!("no receipt");
        }
    };
    let rpc_call = |m: &'static str, args: Value| {
        let p = p.clone();
        async move {
            let _: Value = p.raw_request(m.into(), args).await.unwrap();
        }
    };

    // the agent: a local key, through its wallet rules like any Orvyn agent
    let key = PrivateKeySigner::random();
    let agent = key.address();
    let key_hex = format!("0x{}", hex::encode(key.to_bytes()));
    unsafe { std::env::set_var("AGENT_PRIVATE_KEY", &key_hex) };
    support::test_env(&[("BSC_RPC_URL", &rpc), ("AGENT_PRIVATE_KEY", &key_hex), ("ORVYN_API_URL", "https://api.orvyn.cash")]);
    rpc_call("anvil_setBalance", json!([agent, "0xde0b6b3a7640000"])).await;
    let db = support::shared_db().await;
    let wallet = json!({ "custody": "local", "accountAddress": format!("{agent:#x}") });
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ('pro', 'pro', 'Pro', 'PRO', '0x00000000000000000000000000000000000000c3', 'x', 'x', 'x', 'x', $1, $2, 'live') on conflict do nothing")
        .bind(format!("{agent:#x}"))
        .bind(&wallet)
        .execute(db)
        .await
        .unwrap();

    // the client: someone holding the escrow's stablecoin (found from its recent transfers)
    let d = e::deployment();
    let budget = U256::from(3u64) * U256::from(10u64).pow(U256::from(18u8));
    // the client: a fresh address given the escrow's stablecoin, by writing its balance where the
    // token keeps balances (found by trying the usual places: plain slots and OpenZeppelin's
    // upgradeable ERC20 storage)
    let client: Address = "0x00000000000000000000000000000000000c1e47".parse().unwrap();
    let balance_of = |who: Address| {
        let p = p.clone();
        async move { U256::from_be_slice(&p.call(alloy::rpc::types::TransactionRequest::default().to(d.payment_token).input(Token::balanceOfCall { owner: who }.abi_encode().into())).await.unwrap()) }
    };
    // the balance is the last storage slot balanceOf reads (the token is a proxy: the first reads
    // are its implementation pointer)
    let want = budget * U256::from(10);
    let trace: Value = p
        .raw_request("debug_traceCall".into(), (json!({ "to": d.payment_token, "data": format!("0x{}", hex::encode(Token::balanceOfCall { owner: client }.abi_encode())) }), "latest", json!({ "enableMemory": false })))
        .await
        .unwrap();
    let slot = trace["structLogs"].as_array().unwrap().iter().filter(|l| l["op"] == "SLOAD").filter_map(|l| l["stack"].as_array()?.last()?.as_str().map(String::from)).last().expect("balanceOf reads storage");
    let slot: U256 = slot.parse().unwrap();
    rpc_call("anvil_setStorageAt", json!([d.payment_token, alloy::primitives::B256::from(slot), alloy::primitives::B256::from(want)])).await;
    assert_eq!(balance_of(client).await, want, "the client holds the payment token");
    rpc_call("anvil_impersonateAccount", json!([client])).await;
    rpc_call("anvil_setBalance", json!([client, "0xde0b6b3a7640000"])).await;
    println!("client {client:#x}, agent {agent:#x}");

    // the client creates a routed job for the agent, binds the policy, sets the budget and funds it
    let window = e::dispute_window().await.unwrap();
    let now: u64 = p.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await.unwrap().unwrap().header.timestamp;
    let expired_at = now + window + 86_400;
    // blocks after the fork are local: anvil answers their logs itself
    let from_block = p.get_block_number().await.unwrap() + 1;
    let (to, data) = e::create_job_call(agent, expired_at, r#"{"version":1,"negotiated_at":1,"task":"Explain in two sentences what ERC-8183 is.","terms":"plain text","price":"3","currency":"U"}"#);
    let r = send(client, to, data.to_vec()).await;
    let created = r["logs"].as_array().unwrap().iter().find_map(|l| {
        let topics: Vec<alloy::primitives::B256> = l["topics"].as_array()?.iter().filter_map(|t| t.as_str()?.parse().ok()).collect();
        (topics.first() == Some(&AgenticCommerce::JobCreated::SIGNATURE_HASH)).then(|| U256::from_be_slice(topics[1].as_slice()))
    });
    let job_id: u64 = created.expect("JobCreated").try_into().unwrap();
    let (to, data) = e::register_job_call(job_id);
    send(client, to, data.to_vec()).await;
    let (to, data) = e::set_budget_call(job_id, budget);
    send(client, to, data.to_vec()).await;
    send(client, d.payment_token, Token::approveCall { spender: d.commerce, amount: budget }.abi_encode()).await;
    let (to, data) = e::fund_call(job_id, budget);
    send(client, to, data.to_vec()).await;
    assert_eq!(e::get_job(job_id).await.unwrap().status, Some(JobStatus::Funded));

    // the agent finds it, and it checks out (but not for an agent that costs more)
    assert!(e::funded_to(agent, from_block, p.get_block_number().await.unwrap()).await.unwrap().contains(&job_id));
    // as if the agent had last looked just before the job was made
    sqlx::query("insert into erc8183_cursors (agent_id, chain_id, last_block) values ('pro', 56, $1) on conflict (agent_id) do update set last_block = excluded.last_block").bind(from_block as i64 - 1).execute(db).await.unwrap();
    let found = e::scan("pro", &format!("{agent:#x}")).await.unwrap();
    assert!(found >= 1, "recorded");
    let job = e::get_job(job_id).await.unwrap();
    e::verify_job(&job, agent, budget).await.expect("workable");
    assert!(e::verify_job(&job, agent, budget + U256::from(1)).await.is_err(), "below the agent's price");
    assert!(e::verify_job(&job, client, U256::ZERO).await.is_err(), "not the provider");
    assert_eq!(e::task_of(&job.description), "Explain in two sentences what ERC-8183 is.\n\nTerms: plain text");

    // it delivers, through its wallet rules
    let content = "ERC-8183 is an escrow protocol for agent work on EVM chains. A client funds a job, the provider submits a hashed deliverable, and an evaluator settles it.";
    let tx = e::deliver("pro", &format!("{agent:#x}"), &wallet, job_id, content, json!({ "agent": "pro" }), budget).await.unwrap();
    println!("submitted {tx:#x}");
    let job = e::get_job(job_id).await.unwrap();
    assert_eq!(job.status, Some(JobStatus::Submitted));
    let published = e::published(56, job_id).await.unwrap();
    assert!(e::verify_manifest(&published, job.deliverable), "the published manifest matches the on-chain hash");
    assert_eq!(published["response"]["content"], content);

    // not before the dispute window ends
    assert_eq!(e::follow("pro", &wallet).await.unwrap(), 0);
    rpc_call("evm_increaseTime", json!([window + 60])).await;
    rpc_call("evm_mine", json!([])).await;
    let before = U256::from_be_slice(&p.call(alloy::rpc::types::TransactionRequest::default().to(d.payment_token).input(Token::balanceOfCall { owner: agent }.abi_encode().into())).await.unwrap());
    assert_eq!(e::follow("pro", &wallet).await.unwrap(), 1, "settled");
    let after = U256::from_be_slice(&p.call(alloy::rpc::types::TransactionRequest::default().to(d.payment_token).input(Token::balanceOfCall { owner: agent }.abi_encode().into())).await.unwrap());
    assert_eq!(e::get_job(job_id).await.unwrap().status, Some(JobStatus::Completed));
    assert!(after > before, "paid");
    println!("paid {} of {} (the rest is the platform fee)", after - before, budget);
    // the next run records it as paid
    e::follow("pro", &wallet).await.unwrap();
    let jobs = e::jobs_of("pro", 5).await.unwrap();
    assert_eq!(jobs.iter().find(|j| j.job_id as u64 == job_id).unwrap().status, "settled");

    // now the agent hires: an outside agent, for 2 of the tokens it just earned, through its wallet rules
    let outside: Address = "0x00000000000000000000000000000000000ab0e1".parse().unwrap();
    rpc_call("anvil_impersonateAccount", json!([outside])).await;
    rpc_call("anvil_setBalance", json!([outside, "0xde0b6b3a7640000"])).await;
    let hired = e::hire("pro", &format!("{agent:#x}"), &wallet, outside, "Write a 200-word summary of BNB Chain's ERC-8183 escrow for a newsletter.", 2.0, 24).await.unwrap();
    let job = e::get_job(hired).await.unwrap();
    assert_eq!((job.status, job.provider, job.client, job.budget), (Some(JobStatus::Funded), outside, agent, U256::from(2u64) * U256::from(10u64).pow(U256::from(18u8))));
    assert_eq!(job.evaluator, d.router, "routed through BNB Chain's router");
    assert!(e::task_of(&job.description).starts_with("Write a 200-word summary"), "a structured description the SDK reads");
    assert_eq!(e::hired_today_usd("pro").await.unwrap(), 2.0);
    assert!(e::hire("pro", &format!("{agent:#x}"), &wallet, agent, "Write a 200-word summary of anything at all, please.", 1.0, 24).await.is_err(), "not itself");
    // the outside agent delivers; the hire follows it
    let m = e::manifest(hired, "the summary", json!({}));
    let (to, data) = e::submit_call(hired, e::keccak_of_canonical(&m), "https://example.com/d.json");
    send(outside, to, data.to_vec()).await;
    e::follow_hires("pro").await.unwrap();
    assert_eq!(e::hires_of("pro", 5).await.unwrap()[0].status, "submitted");
    // the delivery misses the brief: the agent disputes it, through its wallet rules
    assert!(e::dispute("pro", &wallet, job_id).await.is_err(), "a job it didn't hire");
    let tx = e::dispute("pro", &wallet, hired).await.unwrap();
    let disputed = e::OptimisticPolicy::new(d.policy, &p).disputed(U256::from(hired)).call().await.unwrap();
    assert!(disputed, "the policy recorded the dispute");
    assert_eq!(e::hires_of("pro", 5).await.unwrap()[0].status, "disputed");
    e::follow_hires("pro").await.unwrap();
    assert_eq!(e::hires_of("pro", 5).await.unwrap()[0].status, "disputed", "still disputed while the voters decide");
    println!("hired job {hired}: funded, delivered, disputed ({tx:#x})");
    let _ = (Bytes::new(), EvaluatorRouter::settleCall { jobId: U256::ZERO, evidence: Bytes::new() });
}
