//! Linking an Agent ID to an agent with the EIP-712 signature of the wallet that holds it (Binance's
//! Agentic Wallet), against a registry the test controls:
//! - only the agent's owner starts it; in the agent's own wallet or its owner's there's nothing to
//!   sign; anywhere else that wallet signs typed data naming the agent;
//! - it stays linked while that wallet holds it, and the badge goes when it moves;
//! - an Agent ID moves between one owner's agents: the one that had its name gets a new one. Nothing
//!   changes if it's still linked, or the name is another owner's agent's.
mod support;

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use orvyn_core::agentid;
use orvyn_core::db::Agent;
use serde_json::{json, Value};

static HOLDERS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

fn give(label: &str, wallet: &str) {
    HOLDERS.lock().unwrap().insert(format!("{:064x}", agentid::agent_id_token_id(label)), wallet.trim_start_matches("0x").to_lowercase());
}

fn registry() -> String {
    use axum::routing::post;
    support::serve_forever(axum::Router::new().route(
        "/",
        post(|axum::Json(req): axum::Json<Value>| async move {
            let body = req.to_string();
            let owner = HOLDERS.lock().unwrap().iter().find(|(id, _)| body.contains(id.as_str())).map(|(_, w)| format!("0x{w:0>64}"));
            axum::Json(match (req["method"].as_str(), owner) {
                (Some("eth_call"), Some(o)) => json!({ "jsonrpc": "2.0", "id": req["id"], "result": o }),
                (Some("eth_call"), None) => json!({ "jsonrpc": "2.0", "id": req["id"], "error": { "code": 3, "message": "execution reverted" } }),
                _ => json!({ "jsonrpc": "2.0", "id": req["id"], "result": "0x38" }),
            })
        }),
    ))
}

fn sign(key: &PrivateKeySigner, typed: &Value) -> String {
    let t: alloy::dyn_abi::TypedData = serde_json::from_value(typed.clone()).unwrap();
    format!("0x{}", hex::encode(key.sign_hash_sync(&t.eip712_signing_hash().unwrap()).unwrap().as_bytes()))
}

#[tokio::test]
async fn linking_an_agent_id_to_agents_with_its_wallets_signature() {
    support::test_env(&[("BSC_RPC_URL", &registry())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let person = |n: u32| format!("0x{n:040x}");
    let (bob, owner) = (person(0xb2), person(0xc3));
    let agentic = PrivateKeySigner::random();
    let agentic_addr = format!("{:#x}", agentic.address());
    let other = PrivateKeySigner::random();
    let load = async |id: &str| sqlx::query_as::<_, Agent>("select * from agents where id = $1").bind(id).fetch_one(db).await.unwrap();
    let add = async |id: &str, owner: &str, symbol: &str| {
        sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ($1, $1, $1, $3, $2, 'x', 'x', 'x', 'x', '0x00000000000000000000000000000000000000b1', '{}', 'live')")
            .bind(id).bind(owner).bind(symbol).execute(db).await.unwrap();
        load(id).await
    };
    let bot = add("bot", &owner, "W").await;

    // ---------- in an Agentic Wallet: it signs typed data naming the agent ----------
    give("nova", &agentic_addr);
    let start = agentid::agent_link_start(&bot, "nova.ai").await.unwrap();
    assert_eq!((&start["signType"], &start["signer"]), (&json!("eip712"), &json!(agentic_addr)));
    assert_eq!(start["typedData"]["message"]["target"], "bot");
    let m = start["message"].as_str().unwrap().to_string();
    assert_eq!(agentid::link_agent_signed(&bot, "nova", &m, &sign(&other, &start["typedData"]), None).await.unwrap_err().status(), 403, "another wallet's");
    let linked = agentid::link_agent_signed(&bot, "nova", &m, &sign(&agentic, &start["typedData"]), None).await.unwrap();
    assert_eq!((linked.agent_id_name.as_deref(), linked.handle.as_deref(), agentid::is_premium(&linked)), (Some("nova"), Some("nova"), true));
    assert!(agentid::recheck_agent_id(&linked).await.unwrap(), "it's in the Agentic Wallet, not the agent's own wallet or its owner's");
    assert_eq!(agentid::link_agent_signed(&bot, "nova", &m, &sign(&agentic, &start["typedData"]), None).await.unwrap_err().status(), 409, "a signature works once");
    // if it ever moves, the badge goes
    give("nova", &format!("{:#x}", other.address()));
    assert!(!agentid::recheck_agent_id(&load("bot").await).await.unwrap());

    // ---------- in its owner's wallet: nothing to sign ----------
    give("sol", &owner);
    assert_eq!(agentid::agent_link_start(&load("bot").await, "sol").await.unwrap()["message"], Value::Null);

    // ---------- moving one between an owner's agents ----------
    let handle = async |id: &str| load(id).await.handle.unwrap();
    let link_to = async |id: &str| {
        let agent = load(id).await;
        let s = agentid::agent_link_start(&agent, "nova").await?;
        agentid::link_agent_signed(&agent, "nova", s["message"].as_str().unwrap(), &sign(&agentic, &s["typedData"]), None).await
    };
    let logs = async |id: &str| sqlx::query_scalar::<_, String>("select message from agent_logs where agent_id = $1 order by id desc limit 1").bind(id).fetch_one(db).await.unwrap();
    give("nova", &agentic_addr);
    let (_rival, _third) = (add("rival", &bob, "R").await, add("third", &owner, "ATLAS").await);
    assert_eq!((handle("bot").await.as_str(), load("bot").await.agent_id_name), ("nova", None), "unlinked, and still called nova");

    // another owner's agent: that doesn't take an agent's name from someone else
    let e = link_to("rival").await.unwrap_err();
    assert!(e.message.contains("used by another agent"), "{}", e.message);
    assert_eq!((handle("bot").await.as_str(), handle("rival").await.as_str()), ("nova", "rival"));
    let links = async || sqlx::query_scalar::<_, String>("select holder from agent_id_links where label = 'nova'").fetch_all(db).await.unwrap();
    assert!(links().await.is_empty(), "and it isn't linked");

    // the same owner's: the name moves, and the first agent gets a new one and keeps its history
    for task in ["orvyn-id", "billing", "agent-id"] {
        sqlx::query("insert into jobs (agent_id, task, next_run_at) values ('bot', $1, now() + interval '1 day'), ('third', $1, now() + interval '1 day')").bind(task).execute(db).await.unwrap();
    }
    sqlx::query("insert into knowledge_docs (agent_id, title, content) values ('bot', 'kept', 'kept')").execute(db).await.unwrap();
    link_to("third").await.unwrap();
    let t = load("third").await;
    assert_eq!((t.handle.as_deref(), t.agent_id_name.as_deref(), agentid::is_premium(&t)), (Some("nova"), Some("nova"), true));
    let first = load("bot").await;
    let new_name = first.handle.clone().unwrap();
    assert!(new_name.starts_with('w') && new_name.len() == 5 && new_name[1..].chars().all(|c| c.is_ascii_digit()), "{new_name}: from its ticker, like a new agent's");
    assert_eq!((first.agent_id_name.as_deref(), agentid::is_premium(&first)), (None, false));
    let kept: i64 = sqlx::query_scalar("select count(*) from knowledge_docs where agent_id = 'bot'").fetch_one(db).await.unwrap();
    assert_eq!(kept, 1);
    assert!(logs("bot").await.contains(&format!("now linked to third. This agent's new address is {new_name}@orvyn.cash")), "{}", logs("bot").await);
    assert!(logs("third").await.contains("address is now nova@orvyn.cash"));
    let due: Vec<String> = sqlx::query_scalar("select agent_id || ' ' || task from jobs where next_run_at <= now() order by 1").fetch_all(db).await.unwrap();
    assert_eq!(due, ["bot billing", "bot orvyn-id", "third billing", "third orvyn-id"]);

    // while it's linked it stays put, and nobody is renamed
    let e = link_to("bot").await.unwrap_err();
    assert!(e.message.contains("already linked to an agent"), "{}", e.message);
    assert_eq!((handle("third").await.as_str(), handle("bot").await), ("nova", new_name.clone()));

    // and back again
    agentid::unlink("agent:third").await.unwrap();
    link_to("bot").await.unwrap();
    let back = handle("third").await;
    assert!(handle("bot").await == "nova" && back.starts_with("atlas") && back != "atlas", "{back}");
    assert_eq!(links().await, ["agent:bot"]);
}
