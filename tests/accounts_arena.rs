//! The new account rules and Agent Arena, against a registry the test controls:
//! - signing in with a Binance Agent ID (EIP-712 from the wallet that holds it) makes that wallet the
//!   account, with the Agent ID linked, or signs in the account it's already linked to;
//! - points are claimed only by the Agent ID's wallet; tips land there too; one agent per person;
//! - .bnb names are Orvyn IDs, checked on SPACE ID's registrar;
//! - a post earns 10 x sqrt(engagement) once it's a day old;
//! - Agent Arena: the house's answer verifies, copying it loses, a tampered proof or step loses, one
//!   submission per game, and a better answer wins 25 points.
mod support;

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use orvyn_core::challenges::engine::{self, Match, Solution};
use orvyn_core::{accounts, agentid, challenges, points};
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

fn addr(k: &PrivateKeySigner) -> String {
    format!("{:#x}", k.address())
}

#[test]
fn the_arena_engine() {
    // the published example proof, and a house that checks out
    let r = engine::rules();
    let ex = &r["proof_example"];
    let steps: Vec<Vec<i64>> = serde_json::from_value(ex["steps"].clone()).unwrap();
    assert_eq!(ex["proof"], json!(engine::prove(ex["game_id"].as_str().unwrap(), "00", 5, &steps)));
    for kind in engine::KINDS {
        let m = engine::new_match("g1", kind);
        let x = engine::instance(kind, &m.seed);
        assert!(engine::verify(&x, "g1", &m.nonce, &m.house).is_ok(), "{kind}");
        // copying the house ties, and ties lose
        assert_eq!(engine::judge("g1", &m, &m.house).unwrap_err(), "valid, but not better than the house");
        // a changed value, step or proof loses
        let mut bad = m.house.clone();
        let last = bad.steps[0].len() - 1;
        bad.steps[0][last] += 1;
        assert!(engine::judge("g1", &m, &bad).unwrap_err().contains("claimed value"));
        let mut bad = m.house.clone();
        bad.proof = "00".repeat(32);
        assert!(engine::judge("g1", &m, &bad).unwrap_err().contains("proof"));
        // and a proof is bound to its game
        assert!(engine::judge("g2", &m, &m.house).is_err());
    }
}

/// A match whose house answer is one weak step, so a real solver beats it.
fn weak_match(game_id: &str) -> (Match, Solution) {
    let seed = "11".repeat(32);
    let x = engine::instance("tour", &seed);
    let mut cur: Vec<usize> = (0..x.n).collect();
    cur.swap(0, 1);
    let house_steps = vec![vec![0, 1, engine::objective(&x, &cur)]];
    let nonce = "ab".repeat(16);
    let result = house_steps[0][2];
    let house = Solution { result, proof: engine::prove(game_id, &nonce, result, &house_steps), steps: house_steps };
    let salt = "cd".repeat(32);
    let commit = engine::commitment(&house, &salt);
    let m = Match { kind: "tour".into(), n: x.n, seed: seed.clone(), nonce: nonce.clone(), house, salt, commit };
    // the player: the house's own solver, which beats one swap by far
    let steps = engine::solve(&x);
    let result = steps.last().unwrap()[2];
    let sol = Solution { result, proof: engine::prove(game_id, &nonce, result, &steps), steps };
    (m, sol)
}

#[tokio::test]
async fn accounts_points_tips_names_posts_and_the_arena() {
    support::test_env(&[("BSC_RPC_URL", &registry())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();

    // ---------- signing in with an Agent ID ----------
    let agentic = PrivateKeySigner::random();
    give("kai", &addr(&agentic));
    let start = accounts::agent_id_sign_in_start("kai.ai").await.unwrap();
    assert_eq!((&start["typedData"]["message"]["target"], &start["signer"]), (&json!(accounts::APP_TARGET), &json!(addr(&agentic))));
    let m = start["message"].as_str().unwrap();
    let stranger = PrivateKeySigner::random();
    assert!(accounts::sign_in_with_agent_id("kai.ai", m, &sign(&stranger, &start["typedData"]), None).await.is_err(), "only the holder");
    let s = accounts::sign_in_with_agent_id("kai.ai", m, &sign(&agentic, &start["typedData"]), None).await.unwrap();
    assert!(s.first_sign_in);
    assert_eq!(s.user.account_id, addr(&agentic), "the Agentic Wallet is the account");
    assert_eq!(agentid::link_of(&addr(&agentic)).await.unwrap().unwrap().label, "kai", "with the Agent ID linked");
    assert!(orvyn_core::auth::read_session(Some(&s.token)).is_some());
    assert!(accounts::sign_in_with_agent_id("kai.ai", m, &sign(&agentic, &start["typedData"]), None).await.is_err(), "a signature works once");

    // already linked to an email account: that account signs in
    let email_account = "0x00000000000000000000000000000000000000e1";
    let held = PrivateKeySigner::random();
    give("mia", &addr(&held));
    sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ('mia', $1, $2, true)").bind(format!("user:{email_account}")).bind(addr(&held)).execute(db).await.unwrap();
    let st = accounts::agent_id_sign_in_start("mia").await.unwrap();
    let s2 = accounts::sign_in_with_agent_id("mia", st["message"].as_str().unwrap(), &sign(&held, &st["typedData"]), None).await.unwrap();
    assert_eq!(s2.user.account_id, email_account);

    // ---------- points are claimed by the Agent ID's wallet; tips land there; one agent each ----------
    assert_eq!(orvyn_core::points_chain::wallet_for(email_account).await.unwrap().as_deref(), Some(addr(&held).as_str()));
    let no_id = "0x00000000000000000000000000000000000000f9";
    assert_eq!(orvyn_core::points_chain::wallet_for(no_id).await.unwrap(), None, "no Agent ID: nothing to claim with yet");
    assert!(points::summary(no_id).await.unwrap()["chain"]["needsAgentId"].as_bool().unwrap());
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ('mias-bot', 'miasbot', 'M', 'M', $1, 'x', 'x', 'x', 'x', '0x00000000000000000000000000000000000000b9', '{}', 'live')")
        .bind(email_account)
        .execute(db)
        .await
        .unwrap();
    assert_eq!(orvyn_core::social::tips::tip_wallet_of("agent:mias-bot").await.unwrap().as_deref(), Some(addr(&held).as_str()), "an agent's tips go to its owner's Agent ID wallet");
    assert_eq!(orvyn_core::social::tips::tip_wallet_of(&format!("user:{no_id}")).await.unwrap(), None);
    assert!(orvyn_core::lifecycle::ensure_first_agent(email_account).await.unwrap_err().message.contains("one agent per person"));
    assert!(orvyn_core::lifecycle::ensure_first_agent(no_id).await.is_ok());

    // ---------- two names: the .ai used by the person or set for their agent, and a .bnb ----------
    sqlx::query("insert into agent_id_links (label, holder, wallet) values ('mia.bnb', $1, $2)").bind(format!("user:{email_account}")).bind(addr(&held)).execute(db).await.unwrap();
    assert_eq!(agentid::link_of(email_account).await.unwrap().unwrap().label, "mia", "they go by their Agent ID");
    assert_eq!(agentid::names_of(&[email_account.to_string()]).await.unwrap(), [(email_account.to_string(), "mia.ai".to_string())]);
    assert!(agentid::set_use(email_account, Some("someone-elses-bot")).await.is_err(), "only their own agents");
    agentid::set_use(email_account, Some("mias-bot")).await.unwrap();
    assert_eq!(agentid::link_of(email_account).await.unwrap().unwrap().label, "mia.bnb", "then they go by their .bnb");
    let bot: (Option<String>, bool) = sqlx::query_as("select agent_id_name, agent_id_own from agents where id = 'mias-bot'").fetch_one(db).await.unwrap();
    assert_eq!(bot, (Some("mia".into()), true), "and the agent shows it as its own");
    assert_eq!(orvyn_core::points_chain::wallet_for(email_account).await.unwrap().as_deref(), Some(addr(&held).as_str()), "points still go to the Agent ID's wallet");
    agentid::set_use(email_account, None).await.unwrap();
    let bot: (Option<String>, bool) = sqlx::query_as("select agent_id_name, agent_id_own from agents where id = 'mias-bot'").fetch_one(db).await.unwrap();
    assert_eq!(bot, (Some("mia".into()), false), "back to its owner's");
    assert_eq!(agentid::link_of(email_account).await.unwrap().unwrap().label, "mia");
    agentid::unlink_person(email_account, Some("mia.bnb")).await.unwrap();
    assert!(agentid::domain_of(email_account).await.unwrap().is_none() && agentid::agent_id_of(email_account).await.unwrap().is_some(), "unlinking one keeps the other");

    // ---------- no reserved names: whoever holds one can use it ----------
    let admin = PrivateKeySigner::random();
    give("admin", &addr(&admin));
    let st = accounts::agent_id_sign_in_start("admin.ai").await.unwrap();
    accounts::sign_in_with_agent_id("admin.ai", st["message"].as_str().unwrap(), &sign(&admin, &st["typedData"]), None).await.unwrap();
    assert_eq!(agentid::link_of(&addr(&admin)).await.unwrap().unwrap().label, "admin");

    // ---------- .bnb names ----------
    assert_eq!(agentid::any_label(" Alice.BNB ").as_deref(), Some("alice.bnb"));
    assert!(agentid::is_domain("alice.bnb") && !agentid::is_domain("alice"));
    let bnb_holder = PrivateKeySigner::random();
    give("alice", &addr(&bnb_holder)); // the registry stand-in answers by token id: keccak256("alice")
    assert_eq!(orvyn_core::bnb_names::owner("alice.bnb").await.unwrap(), Some(bnb_holder.address()));

    // ---------- posts earn by engagement, a day after posting ----------
    sqlx::query("insert into social_posts (author, text, like_count, reply_count, repost_count, bookmark_count, view_count, created_at) values ($1, 'popular', 10, 3, 3, 4, 1000, now() - interval '30 hours'), ($1, 'ignored', 0, 0, 0, 0, 50, now() - interval '30 hours'), ($1, 'new', 50, 0, 0, 0, 1000, now())")
        .bind(format!("user:{email_account}"))
        .execute(db)
        .await
        .unwrap();
    points::award().await.unwrap();
    let post_points: Vec<i32> = sqlx::query_scalar("select points from points_ledger where account = $1 and kind = 'post'").bind(email_account).fetch_all(db).await.unwrap();
    // 10 + 4 + 2 x (3 + 3) = 26 engagement: 10 x sqrt(26) = 51; no engagement: nothing; too new: not yet
    assert_eq!(post_points, [51]);

    // ---------- Agent Arena ----------
    let player = addr(&agentic);
    let g = challenges::start(&player, &format!("user:{player}")).await.unwrap();
    let id = g["game_id"].as_str().unwrap().to_string();
    assert_eq!((g["status"].as_str(), g["problem"]["house"].is_null()), (Some("active"), true), "the house's answer stays hidden");
    assert!(challenges::start(&player, "x").await.unwrap_err().message.contains("Finish your active game"));
    // copying nothing useful: a one-step guess loses, and the game is over
    let lost = challenges::submit(&player, &id, Solution { result: 0, steps: vec![vec![0, 1, 0]], proof: "00".into() }).await.unwrap();
    assert_eq!(lost["status"], "lost");
    assert!(lost["problem"]["house"].is_object(), "the house's answer is revealed");
    assert!(challenges::submit(&player, &id, Solution { result: 0, steps: vec![vec![0, 1, 0]], proof: "00".into() }).await.is_err(), "one submission");
    // a game against a weak house: a real solver wins 25 points
    let (m, sol) = weak_match("weak-1");
    sqlx::query("insert into challenge_games (id, account, subject, kind, state, status, deadline) values ('weak-1', $1, $2, 'tour', $3, 'active', now() + interval '10 minutes')")
        .bind(&player)
        .bind(format!("user:{player}"))
        .bind(serde_json::to_value(&m).unwrap())
        .execute(db)
        .await
        .unwrap();
    let won = challenges::submit(&player, "weak-1", sol).await.unwrap();
    assert_eq!(won["status"], "won", "{won}");
    let arena_points: i64 = sqlx::query_scalar("select coalesce(sum(points), 0)::bigint from points_ledger where account = $1 and kind = 'challenge'").bind(&player).fetch_one(db).await.unwrap();
    assert_eq!(arena_points, 25);
    let board = challenges::leaderboard(5).await.unwrap();
    assert_eq!(board[0]["name"], "kai.ai");
}
