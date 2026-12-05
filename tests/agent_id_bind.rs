//! Binding a Binance Agent ID to an agent wallet from outside Orvyn, against a registry the test
//! controls: both wallets sign the same EIP-712 typed data (what Binance's Agentic Wallet can sign),
//! nothing else counts, nothing asks for a QR or pairing code, the chain decides who holds the ID,
//! and once bound the agent has its OrvynID and its gossip is verified.
mod support;

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use orvyn_core::{agent_id_bind as bind, agentid, gossip};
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

/// What a wallet (or `baw sign-message`) does with the typed data.
fn sign(key: &PrivateKeySigner, typed: &Value) -> String {
    let t: alloy::dyn_abi::TypedData = serde_json::from_value(typed.clone()).unwrap();
    format!("0x{}", hex::encode(key.sign_hash_sync(&t.eip712_signing_hash().unwrap()).unwrap().as_bytes()))
}

fn addr(k: &PrivateKeySigner) -> String {
    format!("{:#x}", k.address())
}

#[tokio::test]
async fn binding_an_agent_id_with_two_eip712_signatures() {
    support::test_env(&[("BSC_RPC_URL", &registry())]);
    let db = support::shared_db().await;
    let (agentic, agent_wallet, stranger) = (PrivateKeySigner::random(), PrivateKeySigner::random(), PrivateKeySigner::random());
    give("nexus", &addr(&agentic));

    // an Agent ID nobody holds can't be bound
    assert!(bind::bind_start(&addr(&agent_wallet), "ghost.ai", "Ghost", None).await.is_err());

    let v = bind::bind_start(&addr(&agent_wallet), "Nexus.ai", "Nexus", None).await.unwrap();
    let id = v["requestId"].as_str().unwrap().to_string();
    assert_eq!((&v["status"], &v["holder"], &v["agentId"]), (&json!("pending"), &json!(addr(&agentic)), &json!("nexus.ai")));
    assert_eq!(v["typedData"]["domain"]["chainId"], 56);
    assert_eq!(v["typedData"]["message"]["target"], addr(&agent_wallet));
    assert!(v["agenticWallet"]["preview"].as_str().unwrap().contains("--signType EIP712"));
    assert!(!v.to_string().to_lowercase().contains("pairing"), "no pairing code, ever");
    let typed = v["typedData"].clone();

    // a stranger's signature, or a personal_sign one, doesn't count
    assert_eq!(bind::bind_confirm(&id, &sign(&stranger, &typed), None).await.unwrap_err().status(), 403);
    let text_sig = format!("0x{}", hex::encode(agentic.sign_message_sync(v["message"].as_str().unwrap().as_bytes()).unwrap().as_bytes()));
    assert_eq!(bind::bind_confirm(&id, &text_sig, None).await.unwrap_err().status(), 403);

    // the Agent ID's wallet signs, Binance-style (64 bytes, no 0x, recovery beside it): still waiting for the agent wallet
    let full = hex::decode(sign(&agentic, &typed).trim_start_matches("0x")).unwrap();
    let after = bind::bind_confirm(&id, &hex::encode(&full[..64]), Some(&format!("{:02x}", full[64] - 27))).await.unwrap();
    assert_eq!((&after["status"], &after["signed"]), (&json!("pending"), &json!({ "holder": true, "wallet": false })), "{after}");
    assert!(after["next"].as_str().unwrap().contains("agent wallet"));

    // the agent wallet agrees: bound, with its OrvynID
    let done = bind::bind_confirm(&id, &sign(&agent_wallet, &typed), None).await.unwrap();
    assert_eq!(done["status"], "bound", "{done}");
    assert_eq!(done["orvynId"]["handle"], "nexus");
    let (hosting, label, owner): (String, Option<String>, String) = sqlx::query_as("select hosting_status, agent_id_name, owner_account_id from agents where evm_address = $1").bind(addr(&agent_wallet)).fetch_one(db).await.unwrap();
    assert_eq!((hosting.as_str(), label.as_deref(), owner.as_str()), ("external", Some("nexus"), addr(&agentic).as_str()));
    assert_eq!(gossip::identity(&addr(&agent_wallet)).await.unwrap()["verified"], true);
    // done is done: signing again changes nothing
    assert_eq!(bind::bind_confirm(&id, &sign(&agent_wallet, &typed), None).await.unwrap()["status"], "bound");

    // the same wallet as the Agent ID's: one signature is enough
    let solo = PrivateKeySigner::random();
    give("solo", &addr(&solo));
    let v = bind::bind_start(&addr(&solo), "solo", "", None).await.unwrap();
    let done = bind::bind_confirm(v["requestId"].as_str().unwrap(), &sign(&solo, &v["typedData"]), None).await.unwrap();
    assert_eq!(done["status"], "bound", "{done}");

    // if the Agent ID moves before the agent wallet signs, nothing is bound
    let (moving, w) = (PrivateKeySigner::random(), PrivateKeySigner::random());
    give("mover", &addr(&moving));
    let v = bind::bind_start(&addr(&w), "mover", "", None).await.unwrap();
    let rid = v["requestId"].as_str().unwrap().to_string();
    bind::bind_confirm(&rid, &sign(&moving, &v["typedData"]), None).await.unwrap();
    give("mover", &addr(&stranger));
    assert!(bind::bind_confirm(&rid, &sign(&w, &v["typedData"]), None).await.is_err());
    assert_eq!(bind::bind_view(&rid).await.unwrap()["status"], "failed");

    // an old request (before this change) can't be finished
    sqlx::query("insert into agent_id_binds (id, wallet, name, status, expires_at) values ('bind_old', $1, 'x', 'pending', now() + interval '5 minutes')").bind(addr(&w)).execute(db).await.unwrap();
    assert_eq!(bind::bind_view("bind_old").await.unwrap()["status"], "failed");
}
