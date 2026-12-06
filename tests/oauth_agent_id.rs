//! Sign in with Agent ID (OAuth): the wallet that holds a Binance Agent ID signs EIP-712 typed data
//! naming the app, and gets tokens; only that wallet's signature counts, once; only identity scopes;
//! the token is for whoever the Agent ID is linked to on Orvyn, or the Agent ID itself, and stops
//! working when it moves.
mod support;

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};

use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use orvyn_core::{agentid, oauth};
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

fn form(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[tokio::test]
async fn signing_in_with_an_agent_id() {
    let v: Value = serde_json::from_str(include_str!("vectors/oauth.json")).unwrap();
    support::test_env(&[("BSC_RPC_URL", &registry())]);
    unsafe {
        std::env::set_var("ORVYN_OAUTH_SIGNING_KEY", v["keyBase64"].as_str().unwrap());
        std::env::set_var("ORVYN_OAUTH_ISSUER", "https://api.test");
    }
    let db = support::shared_db().await;
    let (holder, stranger) = (PrivateKeySigner::random(), PrivateKeySigner::random());
    let holder_addr = format!("{:#x}", holder.address());
    give("nexus", &holder_addr);
    let input: oauth::ClientInput = serde_json::from_value(json!({ "name": "Quill", "type": "public", "redirectUris": ["https://quill.example/cb"], "scopes": ["openid", "profile", "wallet", "agent", "offline_access"] })).unwrap();
    let (client, _) = oauth::register_client("0xdev", &input, false, None).await.unwrap();
    let id = client["id"].as_str().unwrap().to_string();
    assert!(oauth::discovery()["grant_types_supported"].as_array().unwrap().iter().any(|g| g == oauth::AGENT_ID_GRANT));

    // the challenge: typed data naming the app, signed by the Agent ID's wallet with baw
    let c = oauth::agent_id_challenge(&id, "Nexus.ai").await.unwrap();
    assert_eq!((&c["typedData"]["message"]["target"], &c["signer"]), (&json!(id), &json!(holder_addr)));
    assert!(c["agenticWallet"]["preview"].as_str().unwrap().contains("--signType EIP712"));
    assert!(oauth::agent_id_challenge(&id, "ghost.ai").await.is_err());
    let message = c["message"].as_str().unwrap().to_string();
    let token = |sig: String, scope: &str| {
        let (id, message, scope) = (id.clone(), message.clone(), scope.to_string());
        async move { oauth::token_request(&form(&[("grant_type", oauth::AGENT_ID_GRANT), ("client_id", &id), ("agent_id", "nexus.ai"), ("message", &message), ("signature", &sig), ("scope", &scope)]), None, None).await }
    };
    assert_eq!(token(sign(&stranger, &c["typedData"]), "openid agent").await.unwrap_err().code, "invalid_grant", "only the holder's signature");
    assert_eq!(token(sign(&holder, &c["typedData"]), "openid social").await.unwrap_err().code, "invalid_scope", "identity only");

    let t = token(sign(&holder, &c["typedData"]), "openid profile wallet agent offline_access").await.unwrap();
    let idt = oauth::verify_jwt(t["id_token"].as_str().unwrap(), Some("JWT")).unwrap();
    assert_eq!((&idt["sub"], &idt["orvyn_subject_type"], &idt["agent_id_name"], &idt["agent_id_wallet"]), (&json!("agentid:nexus"), &json!("agent_id"), &json!("nexus.ai"), &json!(holder_addr)));
    assert_eq!(token(sign(&holder, &c["typedData"]), "openid agent").await.unwrap_err().code, "invalid_grant", "a signature works once");

    // if the Agent ID moves, its sign-in stops working
    let refresh = t["refresh_token"].as_str().unwrap().to_string();
    give("nexus", &format!("{:#x}", stranger.address()));
    assert!(oauth::token_request(&form(&[("grant_type", "refresh_token"), ("client_id", &id), ("refresh_token", &refresh)]), None, None).await.is_err());

    // linked on Orvyn to a person: the token is for that person
    give("nexus", &holder_addr);
    let person = "0x4444444444444444444444444444444444444444";
    sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ('nexus', $1, $2, true)").bind(format!("user:{person}")).bind(&holder_addr).execute(db).await.unwrap();
    let c = oauth::agent_id_challenge(&id, "nexus").await.unwrap();
    let t = oauth::token_request(&form(&[("grant_type", oauth::AGENT_ID_GRANT), ("client_id", &id), ("agent_id", "nexus"), ("message", c["message"].as_str().unwrap()), ("signature", &sign(&holder, &c["typedData"])), ("scope", "openid agent")]), None, None).await.unwrap();
    let idt = oauth::verify_jwt(t["id_token"].as_str().unwrap(), Some("JWT")).unwrap();
    assert_eq!((&idt["sub"], &idt["agent_id_name"]), (&json!(format!("user:{person}")), &json!("nexus.ai")));
}
