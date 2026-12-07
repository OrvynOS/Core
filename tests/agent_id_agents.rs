//! A Binance Agent ID is a person's: when they link it, every agent they own shows it (verified,
//! "by alice.ai"), and it goes from all of them when they unlink it or it moves away. Agents keep
//! their own handles, and nothing is gated on it.
mod support;

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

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

#[tokio::test]
async fn a_persons_agent_id_shows_on_all_their_agents() {
    support::test_env(&[("BSC_RPC_URL", &registry())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let owner = "0x00000000000000000000000000000000000000c3";
    let other = "0x00000000000000000000000000000000000000d4";
    let load = async |id: &str| sqlx::query_as::<_, Agent>("select * from agents where id = $1").bind(id).fetch_one(db).await.unwrap();
    for (id, who) in [("bot", owner), ("bot-2", owner), ("theirs", other)] {
        sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ($1, $1, $1, 'W', $2, 'x', 'x', 'x', 'x', '0x00000000000000000000000000000000000000b1', '{}', 'live')")
            .bind(id)
            .bind(who)
            .execute(db)
            .await
            .unwrap();
    }
    assert!(!agentid::owner_verified(&load("bot").await));

    // the owner links nova.ai (in the wallet they signed in with): both their agents show it
    give("nova", owner);
    agentid::link_person(owner, "nova.ai", None, None).await.unwrap();
    for id in ["bot", "bot-2"] {
        let a = load(id).await;
        assert_eq!((agentid::owner_agent_id(&a), a.handle.as_deref()), (Some("nova.ai".to_string()), Some(id)), "shown, and the agent keeps its own handle");
    }
    assert_eq!(agentid::owner_agent_id(&load("theirs").await), None, "not someone else's agents");

    // the owner unlinks it: gone from all their agents
    agentid::unlink_person(owner, None).await.unwrap();
    assert!(!agentid::owner_verified(&load("bot").await) && !agentid::owner_verified(&load("bot-2").await));

}
