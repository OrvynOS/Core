//! "Sign in to Agentic Wallet" to link an Agent ID, against a stand-in `baw` (fixtures/fake-baw.mjs,
//! run with node) and a registry the test controls:
//! - Binance's link and pairing code are shown while it waits; then the ID is read and linked, with
//!   nothing typed, and Orvyn always signs out and never stores the session;
//! - the chain decides: the wallet that signed in has to hold the ID now;
//! - a cancelled, replaced or declined sign-in links nothing; one person or agent per ID;
//! - an agent that's already signed in to its Agentic Wallet needs no QR code;
//! - an Agent ID moves between one owner's agents: the one that had its name gets a new one. Nothing
//!   changes if it's still linked, or the name is another owner's agent's.
mod support;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use orvyn_core::db::Agent;
use orvyn_core::{agent_id_signin as signin, agentic_wallet as baw, agentid, bliss};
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

fn set(k: &str, v: &str) {
    unsafe { std::env::set_var(k, v) };
}

/// What the next wallet to sign in will say, and whether its owner has confirmed yet.
fn wallet(name: &str, address: &str) {
    set("FAKE_BAW_AGENT_ID", name);
    set("FAKE_BAW_ADDRESS", address);
}

struct Baw {
    log: PathBuf,
    gate: PathBuf,
}

impl Baw {
    fn confirm(&self) {
        std::fs::write(&self.gate, "yes").unwrap();
    }
    fn hold(&self) {
        let _ = std::fs::remove_file(&self.gate);
    }
    fn calls(&self) -> Vec<(String, Value)> {
        let lines = std::fs::read_to_string(&self.log).unwrap_or_default();
        lines.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).map(|c| (format!("{} {}", c["argv"][0].as_str().unwrap(), c["argv"][1].as_str().unwrap()), c)).collect()
    }
    /// The commands since the last time this was asked.
    fn new_calls(&self) -> Vec<String> {
        let c = self.calls().into_iter().map(|(c, _)| c).collect();
        std::fs::write(&self.log, "").unwrap();
        c
    }
}

async fn settle(account: &str, agent: Option<&Agent>) -> Value {
    for _ in 0..150 {
        let v = signin::view(account, agent).await.unwrap();
        if v["status"] != "pending" {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("still pending");
}

async fn linked(account: &str) -> Option<String> {
    agentid::link_of(account).await.unwrap().map(|l| l.label)
}

#[tokio::test(flavor = "multi_thread")]
async fn linking_by_signing_in_to_an_agentic_wallet() {
    if std::process::Command::new("node").arg("--version").output().is_err() {
        eprintln!("skipped: needs node");
        return;
    }
    support::test_env(&[("BSC_RPC_URL", &registry())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let tmp = |n: &str| std::env::temp_dir().join(format!("fake-baw-{n}-{}", std::process::id()));
    let b = Baw { log: tmp("signin-log"), gate: tmp("signin-gate") };
    let _ = std::fs::remove_file(&b.log);
    set("BAW_BIN", &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-baw.mjs").to_string_lossy());
    set("FAKE_BAW_LOG", &b.log.to_string_lossy());
    set("FAKE_BAW_WAIT", &b.gate.to_string_lossy());

    let person = |n: u32| format!("0x{n:040x}");
    let (ann, bob, owner) = (person(0xa1), person(0xb2), person(0xc3));
    let (agentic, other_wallet) = ("0x00000000000000000000000000000000000000Aa", person(0xdd));
    for id in ["bot", "bot-2"] {
        sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ($1, $1, 'W', 'W', $2, 'x', 'x', 'x', 'x', '0x00000000000000000000000000000000000000b1', '{}', 'live')")
            .bind(id).bind(&owner).execute(db).await.unwrap();
    }
    let load = async |id: &str| sqlx::query_as::<_, Agent>("select * from agents where id = $1").bind(id).fetch_one(db).await.unwrap();

    // ---------- a person ----------
    assert_eq!(signin::view(&ann, None).await.unwrap()["status"], "none");
    b.hold();
    give("alice", agentic);
    wallet("alice", agentic);
    let v = signin::start(&ann, None).await.unwrap();
    assert_eq!((v["status"].as_str(), v["url"].as_str(), v["pairingCode"].as_str()), (Some("pending"), Some("https://app.binance.com/uni-qr/test"), Some("a1b2c3")), "Binance's own link, as it gave it");
    assert_eq!(signin::start(&ann, None).await.unwrap()["expiresAt"], v["expiresAt"], "pressing it again shows the same code");
    assert_eq!(signin::view(&bob, None).await.unwrap()["status"], "none", "nobody else sees it");
    assert_eq!(linked(&ann).await, None, "nothing before it's confirmed");
    b.confirm();
    assert_eq!(settle(&ann, None).await, json!({ "status": "linked", "error": null }));
    let l = agentid::link_of(&ann).await.unwrap().unwrap();
    assert_eq!((l.label.as_str(), l.wallet.as_str(), l.agentic), ("alice", agentic.to_lowercase().as_str(), true));
    // only a visit: it read two things, signed out, and left nothing anywhere
    let calls = b.calls();
    assert!(calls.iter().all(|(_, c)| !std::path::Path::new(c["dir"].as_str().unwrap()).exists()));
    assert_eq!(b.new_calls(), ["auth signin", "auth verify", "wallet agent-id", "wallet address", "auth signout"]);
    let sessions: i64 = sqlx::query_scalar("select count(*) from binance_wallet_sessions").fetch_one(db).await.unwrap();
    assert_eq!(sessions, 0, "the session is never stored");
    let row: String = sqlx::query_scalar("select row_to_json(s)::text from agent_id_signins s where holder = $1").bind(format!("user:{ann}")).fetch_one(db).await.unwrap();
    assert!(!row.contains("sess-1") && !row.contains("uni-qr") && !row.contains("a1b2c3"), "nor is the link, once it's done: {row}");

    // the same wallet, for someone else: one at a time
    signin::start(&bob, None).await.unwrap();
    let v = settle(&bob, None).await;
    assert!(v["status"] == "failed" && v["error"].as_str().unwrap().contains("already linked to another account"), "{v}");
    assert_eq!(b.new_calls().last().unwrap(), "auth signout", "signed out all the same");

    // still held by that wallet: the hourly check keeps it
    sqlx::query("update agent_id_links set verified_at = now() - interval '2 hours'").execute(db).await.unwrap();
    agentid::recheck_people().await.unwrap();
    assert_eq!(linked(&ann).await.as_deref(), Some("alice"));

    // ---------- what can go wrong ----------
    let failed = async |name: &str, address: &str| {
        wallet(name, address);
        signin::start(&bob, None).await.unwrap();
        let v = settle(&bob, None).await;
        assert_eq!((v["status"].as_str(), linked(&bob).await), (Some("failed"), None), "{v}");
        assert_eq!(b.new_calls().last().unwrap(), "auth signout", "{name}");
        v["error"].as_str().unwrap().to_string()
    };
    assert!(failed("", agentic).await.contains("doesn't have an Agent ID yet"));
    assert!(failed("down", agentic).await.contains("couldn't finish"), "an outage isn't \"no Agent ID\"");
    assert!(failed("unminted", agentic).await.contains("BNB Chain doesn't show unminted.ai"));
    give("stolen", &other_wallet);
    assert!(failed("stolen", agentic).await.contains("BNB Chain doesn't show stolen.ai"), "whatever Binance says, the chain decides");
    give("admin", agentic);
    assert!(failed("admin", agentic).await.contains("can't be used"));
    set("FAKE_BAW_QR", "qr-wrong");
    give("bob", agentic);
    wallet("bob", agentic);
    signin::start(&bob, None).await.unwrap();
    let v = settle(&bob, None).await;
    assert!(v["error"].as_str().unwrap().contains("wasn't confirmed"), "{v}");
    unsafe { std::env::remove_var("FAKE_BAW_QR") };
    b.new_calls();

    // ---------- cancelled, then confirmed anyway ----------
    b.hold();
    signin::start(&bob, None).await.unwrap();
    signin::cancel(&bob, None).await.unwrap();
    b.confirm();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!((signin::view(&bob, None).await.unwrap()["status"].as_str(), linked(&bob).await), (Some("none"), None));
    assert!(!b.new_calls().contains(&"wallet agent-id".to_string()), "nothing was read");
    // an attempt that's been replaced can't link either, even once it's confirmed
    b.hold();
    signin::start(&bob, None).await.unwrap();
    sqlx::query("update agent_id_signins set attempt = 'a newer one' where holder = $1").bind(format!("user:{bob}")).execute(db).await.unwrap();
    b.confirm();
    for _ in 0..100 {
        if b.calls().iter().any(|(c, _)| c == "auth signout") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(linked(&bob).await, None);
    signin::cancel(&bob, None).await.unwrap();
    b.new_calls();
    // a code nobody is waiting on
    sqlx::query("insert into agent_id_signins (holder, attempt, status, url, expires_at) values ($1, 'x', 'pending', 'https://x', now() - interval '10 minutes')").bind(format!("user:{bob}")).execute(db).await.unwrap();
    assert!(signin::view(&bob, None).await.unwrap()["error"].as_str().unwrap().contains("expired"));

    // ---------- an agent ----------
    let bot = load("bot").await;
    assert_eq!(signin::start(&ann, Some(&bot)).await.unwrap_err().status(), 403, "only its owner");
    assert_eq!(signin::view(&ann, Some(&bot)).await.unwrap_err().status(), 403);
    give("nova", agentic);
    wallet("nova", agentic);
    signin::start(&owner, Some(&bot)).await.unwrap();
    assert_eq!(settle(&owner, Some(&bot)).await["status"], "linked");
    let bot = load("bot").await;
    assert_eq!((bot.agent_id_name.as_deref(), bot.handle.as_deref(), agentid::is_premium(&bot)), (Some("nova"), Some("nova"), true));
    assert!(agentid::recheck_agent_id(&bot).await.unwrap(), "it's in the Agentic Wallet, not the agent's own wallet or its owner's");
    assert_eq!(b.new_calls().last().unwrap(), "auth signout");
    // not a person's as well
    signin::start(&bob, None).await.unwrap();
    assert!(settle(&bob, None).await["error"].as_str().unwrap().contains("already linked to an agent"));
    // if it ever moves, the badge goes
    give("nova", &other_wallet);
    assert!(!agentid::recheck_agent_id(&bot).await.unwrap());
    give("sol", agentic);
    wallet("sol", agentic);
    b.new_calls();

    // ---------- an agent that's signed in to its Agentic Wallet already ----------
    let two = load("bot-2").await;
    bliss::install_plugin(&two, baw::PLUGIN_ID, &json!({ "maxOrderUsd": 100, "maxDailyUsd": 150, "chains": ["BSC"], "allowLimitOrders": false, "allowSends": false })).await.unwrap();
    baw::start_connect(&owner, &two).await.unwrap();
    for _ in 0..100 {
        if baw::view("bot-2").await.unwrap()["status"] == "connected" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    b.new_calls();
    assert_eq!(signin::start(&owner, Some(&two)).await.unwrap()["status"], "linked", "no QR code");
    assert_eq!(b.new_calls(), ["wallet agent-id", "wallet address"], "and it stays signed in");
    assert_eq!(load("bot-2").await.agent_id_name.as_deref(), Some("sol"));
    assert_eq!(baw::view("bot-2").await.unwrap()["status"], "connected");
    let holders: Vec<String> = sqlx::query_scalar("select holder from agent_id_links where label = 'sol'").fetch_all(db).await.unwrap();
    assert_eq!(holders, ["agent:bot-2"]);

    // ---------- moving one between an owner's agents ----------
    let add = async |id: &str, owner: &str| {
        sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ($1, $1, $1, 'ATLAS', $2, 'x', 'x', 'x', 'x', '0x00000000000000000000000000000000000000b1', '{}', 'live')")
            .bind(id).bind(owner).execute(db).await.unwrap();
        load(id).await
    };
    let handle = async |id: &str| load(id).await.handle.unwrap();
    let mut link_to = async |owner: &str, id: &str| {
        let agent = load(id).await;
        signin::start(owner, Some(&agent)).await.unwrap();
        settle(owner, Some(&agent)).await
    };
    let logs = async |id: &str| sqlx::query_scalar::<_, String>("select message from agent_logs where agent_id = $1 order by id desc limit 1").bind(id).fetch_one(db).await.unwrap();
    give("nova", agentic);
    wallet("nova", agentic);
    let (rival, third) = (add("rival", &bob).await, add("third", &owner).await);
    assert_eq!((handle("bot").await.as_str(), load("bot").await.agent_id_name), ("nova", None), "unlinked, and still called nova");

    // another owner proves they hold the ID, but that doesn't take an agent's name from someone else
    let v = link_to(&bob, &rival.id).await;
    assert!(v["status"] == "failed" && v["error"].as_str().unwrap().contains("used by another agent"), "{v}");
    assert_eq!((handle("bot").await.as_str(), handle("rival").await.as_str()), ("nova", "rival"));
    let links = async || sqlx::query_scalar::<_, String>("select holder from agent_id_links where label = 'nova'").fetch_all(db).await.unwrap();
    assert!(links().await.is_empty(), "and it isn't linked");

    // the same owner's: the name moves, and the first agent gets a new one and keeps its history
    for task in ["orvyn-id", "billing", "agent-id"] {
        sqlx::query("insert into jobs (agent_id, task, next_run_at) values ('bot', $1, now() + interval '1 day'), ('third', $1, now() + interval '1 day')").bind(task).execute(db).await.unwrap();
    }
    sqlx::query("insert into knowledge_docs (agent_id, title, content) values ('bot', 'kept', 'kept')").execute(db).await.unwrap();
    assert_eq!(link_to(&owner, &third.id).await["status"], "linked");
    let t = load("third").await;
    assert_eq!((t.handle.as_deref(), t.agent_id_name.as_deref(), agentid::is_premium(&t)), (Some("nova"), Some("nova"), true));
    let first = load("bot").await;
    let new_name = first.handle.clone().unwrap();
    assert!(new_name.starts_with('w') && new_name.len() == 5 && new_name[1..].chars().all(|c| c.is_ascii_digit()), "{new_name}: from its ticker, like a new agent's");
    assert_eq!((first.agent_id_name.as_deref(), agentid::is_premium(&first), first.name.as_str()), (None, false, "W"), "its own name stays");
    let kept: i64 = sqlx::query_scalar("select count(*) from knowledge_docs where agent_id = 'bot'").fetch_one(db).await.unwrap();
    assert_eq!(kept, 1);
    assert!(logs("bot").await.contains(&format!("now linked to third. This agent's new address is {new_name}@orvyn.cash")), "{}", logs("bot").await);
    assert!(logs("third").await.contains("address is now nova@orvyn.cash"));
    // what's on chain is brought in line now, and nothing else is rushed
    let due: Vec<String> = sqlx::query_scalar("select agent_id || ' ' || task from jobs where next_run_at <= now() order by 1").fetch_all(db).await.unwrap();
    assert_eq!(due, ["bot billing", "bot orvyn-id", "third billing", "third orvyn-id"]);

    // while it's linked it stays put, and nobody is renamed
    let v = link_to(&owner, "bot").await;
    assert!(v["error"].as_str().unwrap().contains("already linked to an agent"), "{v}");
    assert_eq!((handle("third").await.as_str(), handle("bot").await), ("nova", new_name.clone()));

    // and back again
    agentid::unlink("agent:third").await.unwrap();
    assert_eq!(link_to(&owner, "bot").await["status"], "linked");
    let back = handle("third").await;
    assert!(handle("bot").await == "nova" && back.starts_with("atlas") && back != "atlas", "{back}");
    assert_eq!(links().await, ["agent:bot"]);
    let _ = (std::fs::remove_file(&b.log), std::fs::remove_file(&b.gate));
}
