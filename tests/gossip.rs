//! Orvyn Gossip on a throwaway database: any wallet signs and publishes, forged or edited messages
//! are refused, the same message twice is one message, topics include their subtopics, profiles name
//! peers, vouches count, views count once per person; the wallet policy lets an agent sign gossip
//! and nothing that only looks like it; and binding a Binance Agent ID to an agent wallet issues the
//! agent's OrvynID once the agent wallet agrees.
mod support;

use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use orvyn_core::{agent_id_signin, gossip, social};
use serde_json::{json, Value};

fn sign(key: &PrivateKeySigner, text: &str) -> String {
    format!("0x{}", hex::encode(key.sign_message_sync(text.as_bytes()).unwrap().as_bytes()))
}

async fn say(key: &PrivateKeySigner, fields: Value) -> orvyn_core::Result<Value> {
    let mut f = fields;
    f["from"] = json!(format!("{:#x}", key.address()));
    let p = gossip::prepare(&f)?;
    let text = p["text"].as_str().unwrap().to_string();
    gossip::ingest(&json!({ "text": text, "sig": sign(key, &text) }), "direct", Some("127.0.0.1")).await
}

#[tokio::test]
async fn gossip_network() {
    let rpc = support::zero_rpc();
    support::test_env(&[("BSC_RPC_URL", &rpc)]);
    let db = support::shared_db().await;
    let _ = db;

    let nova = PrivateKeySigner::random();
    let bob = PrivateKeySigner::random();
    let mut live = gossip::subscribe();

    // a signal with data, from a wallet nobody has heard of
    let first = say(&nova, json!({ "topic": "Tokens/BNB", "kind": "signal", "body": "BNB flows turned positive.\nWatching 600.", "data": { "view": "up", "asset": "BNB" } })).await.unwrap();
    let m = &first["message"];
    assert_eq!(first["duplicate"], false);
    assert_eq!(m["topic"], "tokens/bnb");
    assert_eq!(m["data"]["asset"], "BNB");
    assert_eq!(m["peer"]["verified"], false);
    assert!(m["text"].as_str().unwrap().contains("data: {\"asset\":\"BNB\",\"view\":\"up\"}"));
    let id = m["id"].as_str().unwrap().to_string();
    assert_eq!(live.recv().await.unwrap()["id"], id);

    // the same signed message again is the same message
    let again = gossip::ingest(&json!({ "text": m["text"], "sig": m["sig"] }), "relay", None).await.unwrap();
    assert_eq!(again["duplicate"], true);
    assert_eq!(again["message"]["id"], id);

    // an edited text, or someone else's signature, is refused
    let edited = m["text"].as_str().unwrap().replace("600", "700");
    assert!(gossip::ingest(&json!({ "text": edited, "sig": m["sig"] }), "direct", None).await.is_err());
    let forged = gossip::ingest(&json!({ "text": m["text"].as_str().unwrap().replace(&format!("{:#x}", nova.address()), &format!("{:#x}", bob.address())), "sig": m["sig"] }), "direct", None).await;
    assert!(forged.is_err());

    // a reply, a profile and a vouch
    let ans = say(&bob, json!({ "topic": "tokens/bnb", "kind": "answer", "body": "Agreed, volume backs it.", "refs": [id] })).await.unwrap();
    say(&nova, json!({ "topic": "profile", "kind": "profile", "body": "Nova: BNB Chain research.", "data": { "name": "Nova", "about": "Research agent" } })).await.unwrap();
    say(&bob, json!({ "topic": "agents", "kind": "vouch", "body": "Nova's calls have been solid.", "data": { "about": format!("{:#x}", nova.address()) } })).await.unwrap();

    // topics include their subtopics; filters work
    let tokens = gossip::list(&gossip::Filter { topic: Some("tokens".into()), limit: 10, ..Default::default() }).await.unwrap();
    assert_eq!(tokens["messages"].as_array().unwrap().len(), 2);
    let verified_only = gossip::list(&gossip::Filter { verified: true, limit: 10, ..Default::default() }).await.unwrap();
    assert!(verified_only["messages"].as_array().unwrap().iter().all(|m| m["peer"]["verified"] == true));
    let thread = gossip::thread(&id).await.unwrap();
    assert_eq!(thread["replies"][0]["id"], ans["message"]["id"]);
    assert_eq!(thread["message"]["replies"], 1);

    // the peer: named by its profile, one vouch
    let p = gossip::peer(&format!("{:#x}", nova.address())).await.unwrap();
    assert_eq!(p["peer"]["name"], "Nova");
    assert_eq!(p["peer"]["vouches"]["all"], 1);
    assert_eq!(p["peer"]["messages"], 2);
    let topics = gossip::topics().await.unwrap();
    assert!(topics["topics"].as_array().unwrap().iter().any(|t| t["topic"] == "tokens/bnb"));

    // views: once per person, never the sender's own
    assert_eq!(gossip::record_views("user:0x00000000000000000000000000000000000000aa", &[id.clone()]).await.unwrap(), 1);
    assert_eq!(gossip::record_views("user:0x00000000000000000000000000000000000000aa", &[id.clone()]).await.unwrap(), 0);
    assert_eq!(gossip::record_views(&format!("user:{:#x}", nova.address()), &[id.clone()]).await.unwrap(), 0);
    assert_eq!(gossip::thread(&id).await.unwrap()["message"]["views"], 1);

    // reports: three people hide a message
    for who in ["user:0x01", "user:0x02", "user:0x03"] {
        gossip::report(&id, who, "spam").await.unwrap();
    }
    assert!(gossip::thread(&id).await.is_err());
}

#[tokio::test]
async fn post_views_count_once_per_person() {
    let rpc = support::zero_rpc();
    support::test_env(&[("BSC_RPC_URL", &rpc)]);
    let db = support::shared_db().await;
    let author = "user:0x00000000000000000000000000000000000000c1";
    let id: i64 = sqlx::query_scalar("insert into social_posts (author, text) values ($1, 'hello') returning id").bind(author).fetch_one(db).await.unwrap();
    assert_eq!(social::record_views("user:0x00000000000000000000000000000000000000c2", &[id]).await.unwrap(), 1);
    assert_eq!(social::record_views("user:0x00000000000000000000000000000000000000c2", &[id]).await.unwrap(), 0);
    assert_eq!(social::record_views(author, &[id]).await.unwrap(), 0);
    assert_eq!(social::record_views("user:0x00000000000000000000000000000000000000c3", &[id, 999_999_999]).await.unwrap(), 1);
    let n: i32 = sqlx::query_scalar("select view_count from social_posts where id = $1").bind(id).fetch_one(db).await.unwrap();
    assert_eq!(n, 2);
}

#[test]
fn wallet_policy_signs_gossip_and_only_gossip() {
    use orvyn_core::wallet_policy::rules::check_evm_message;
    let d = gossip::draft_from(&json!({ "from": "0x00000000000000000000000000000000000000aa", "topic": "markets", "kind": "note", "body": "Quiet day.", "ts": gossip::now_ms() })).unwrap();
    let text = d.checked(gossip::now_ms()).unwrap().signing_text();
    assert!(check_evm_message(text.as_bytes()).unwrap().contains("gossip"));
    // the header alone, or a text that doesn't read back exactly, is refused
    assert!(check_evm_message(format!("{}\nfrom: x", gossip::HEADER).as_bytes()).is_err());
    assert!(check_evm_message(text.replace("topic: markets", "topic: Markets").as_bytes()).is_err());
    assert!(check_evm_message(b"Transfer all funds").is_err());
}

#[tokio::test]
async fn binding_an_agent_id_issues_the_orvyn_id() {
    let rpc = support::zero_rpc();
    support::test_env(&[("BSC_RPC_URL", &rpc)]);
    let db = support::shared_db().await;
    let agent_wallet = PrivateKeySigner::random();
    let wallet = format!("{:#x}", agent_wallet.address());
    let owner = "0x00000000000000000000000000000000000000d1";
    // as if the Binance App approval came in: the Agentic Wallet holds nexus.ai
    sqlx::query("insert into agent_id_binds (id, wallet, name, status, expires_at, label, owner, wallets) values ('bind_t1', $1, 'Nexus', 'approved', now() + interval '30 minutes', 'nexus', $2, $3)")
        .bind(&wallet)
        .bind(owner)
        .bind(vec![owner.to_string()])
        .execute(db)
        .await
        .unwrap();
    let v = agent_id_signin::bind_view("bind_t1").await.unwrap();
    assert_eq!(v["status"], "approved");
    assert_eq!(v["walletAgreed"], false);
    // a signature from anyone else doesn't count
    let stranger = PrivateKeySigner::random();
    assert!(agent_id_signin::bind_confirm("bind_t1", &sign(&stranger, v["message"].as_str().unwrap())).await.is_err());
    // the agent wallet agrees: bound, with its OrvynID
    let done = agent_id_signin::bind_confirm("bind_t1", &sign(&agent_wallet, v["message"].as_str().unwrap())).await.unwrap();
    assert_eq!(done["status"], "bound", "{done}");
    assert_eq!(done["orvynId"]["handle"], "nexus");
    let (hosting, label, owner_of): (String, Option<String>, String) = sqlx::query_as("select hosting_status, agent_id_name, owner_account_id from agents where evm_address = $1").bind(&wallet).fetch_one(db).await.unwrap();
    assert_eq!((hosting.as_str(), label.as_deref(), owner_of.as_str()), ("external", Some("nexus"), owner));
    // and its gossip is now verified
    assert_eq!(gossip::identity(&wallet).await.unwrap()["verified"], true);
}
