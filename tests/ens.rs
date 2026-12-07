//! ENS names as Orvyn IDs, against an Ethereum and a BNB Chain the test controls:
//! - who owns a name: ENSv2's owner if it's registered there, ENSv1's (wrapped or not) only if ENSv2
//!   has it reserved, and never one of ENS's own contracts;
//! - linking always needs the owner's signature, checked on Ethereum (never BNB Chain);
//! - alice.ai and alice.eth are different names; one link per person, one person per name;
//! - a name that changes hands is unlinked, and an outage changes nothing.
mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use alloy::primitives::{keccak256, U256};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use orvyn_core::{agentid, arena, ens, social};
use serde_json::{json, Value};

sol! {
    function getSubregistry(string label) returns (address);
    function findOwner(string label) returns (address);
    function getStatus(uint256 anyId) returns (uint8);
    function ownerOf(uint256 id) returns (address);
}

const ROOT: &str = "0x2553c09be6447beffdb86fa622ad41fb8f77a91e";
const V2: &str = "0x00000000000000000000000000000000000000e2";
const V1: &str = "0x57f1887a8bf19b14fc0df6fd9b2acc9af147ea85";
const WRAPPER: &str = "0xd4416b13d2b3a9abae7acd5d6c2bbdbe25686401";
const GRAVEYARD: &str = "0xda021a2c1c2f99574d861ef8c6fa745851beb7f6";

#[derive(Default, Clone)]
struct Name {
    status: u8,
    v2: Option<String>,
    v1: Option<String>,
    wrapped: Option<String>,
    /// Its status the next time it's read: it's upgraded in between.
    then: Option<u8>,
}

static NAMES: LazyLock<Mutex<HashMap<String, Name>>> = LazyLock::new(Default::default);
static AGENT_IDS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);
static DOWN: AtomicBool = AtomicBool::new(false);
/// Whether contract wallets accept signatures, on Ethereum and on BNB Chain.
static ETH_ACCEPTS: AtomicBool = AtomicBool::new(false);
static BSC_ACCEPTS: AtomicBool = AtomicBool::new(false);

fn set(label: &str, n: Name) {
    NAMES.lock().unwrap().insert(label.into(), n);
}
fn v2(owner: &str) -> Name {
    Name { status: 2, v2: Some(owner.into()), ..Default::default() }
}
fn v1(owner: &str) -> Name {
    Name { status: 1, v1: Some(owner.into()), ..Default::default() }
}

fn node(label: &str) -> U256 {
    let join = |p: [u8; 32], l: &str| keccak256([&p[..], keccak256(l.as_bytes()).as_slice()].concat()).0;
    U256::from_be_bytes(join(join([0; 32], "eth"), label))
}

/// None: the contract reverts.
fn ethereum(to: &str, data: &[u8]) -> Option<Vec<u8>> {
    let address = |a: &Option<String>| a.as_ref().map(|a| a.parse::<alloy::primitives::Address>().unwrap());
    let mut names = NAMES.lock().unwrap();
    let by_id = |names: &HashMap<String, Name>, id: U256| names.iter().find(|(l, _)| U256::from_be_bytes(keccak256(l.as_bytes()).0) == id).map(|(l, _)| l.clone());
    if to == ROOT {
        assert_eq!(getSubregistryCall::abi_decode(data).unwrap().label, "eth");
        return Some(V2.parse::<alloy::primitives::Address>().unwrap().abi_encode());
    }
    if to == V2 {
        if let Ok(c) = findOwnerCall::abi_decode(data) {
            return Some(names.get(&c.label).and_then(|n| address(&n.v2)).unwrap_or_default().abi_encode());
        }
        let id = getStatusCall::abi_decode(data).unwrap().anyId;
        let Some(label) = by_id(&names, id) else { return Some(U256::ZERO.abi_encode()) };
        let n = names.get_mut(&label).unwrap();
        let now = n.status;
        if let Some(next) = n.then.take() {
            n.status = next;
        }
        return Some(U256::from(now).abi_encode());
    }
    let id = ownerOfCall::abi_decode(data).ok()?.id;
    if to == V1 {
        return by_id(&names, id).and_then(|l| address(&names[&l].v1)).map(|a| a.abi_encode());
    }
    if to == WRAPPER {
        return Some(names.iter().find(|(l, _)| node(l) == id).and_then(|(_, n)| address(&n.wrapped)).unwrap_or_default().abi_encode());
    }
    None
}

fn chain(is_eth: bool) -> String {
    use axum::routing::post;
    support::serve_forever(axum::Router::new().route(
        "/",
        post(move |axum::Json(req): axum::Json<Value>| async move {
            let tx = &req["params"][0];
            let to = tx["to"].as_str().unwrap_or("").to_lowercase();
            let data = hex::decode(tx["input"].as_str().or(tx["data"].as_str()).unwrap_or("0x").trim_start_matches("0x")).unwrap_or_default();
            let body = req.to_string();
            let answer = if req["method"] != "eth_call" {
                Some(vec![1])
            } else if to.is_empty() {
                // the contract wallet signature check
                Some(vec![u8::from(if is_eth { &ETH_ACCEPTS } else { &BSC_ACCEPTS }.load(Ordering::SeqCst))])
            } else if is_eth {
                ethereum(&to, &data)
            } else {
                AGENT_IDS.lock().unwrap().iter().find(|(id, _)| body.contains(id.as_str())).map(|(_, w)| w.parse::<alloy::primitives::Address>().unwrap().abi_encode())
            };
            axum::Json(match answer {
                _ if is_eth && DOWN.load(Ordering::SeqCst) => json!({ "jsonrpc": "2.0", "id": req["id"], "error": { "code": -32000, "message": "node unavailable" } }),
                Some(out) => json!({ "jsonrpc": "2.0", "id": req["id"], "result": format!("0x{}", hex::encode(out)) }),
                None => json!({ "jsonrpc": "2.0", "id": req["id"], "error": { "code": 3, "message": "execution reverted" } }),
            })
        }),
    ))
}

fn sign(key: &PrivateKeySigner, message: &str) -> String {
    format!("0x{}", hex::encode(key.sign_message_sync(message.as_bytes()).unwrap().as_bytes()))
}

async fn message(who: &str, name: &str) -> String {
    agentid::link_start(who, name).await.unwrap()["message"].as_str().expect("an ENS name always needs a signature").to_string()
}

async fn link(who: &str, name: &str, key: &PrivateKeySigner) -> orvyn_core::error::Result<agentid::Link> {
    let m = message(who, name).await;
    agentid::link_person(who, name, Some((&m, &sign(key, &m))), None).await
}

async fn linked(who: &str) -> Option<String> {
    agentid::link_of(who).await.unwrap().map(|l| l.label)
}

async fn owner(name: &str) -> Option<String> {
    ens::owner(name).await.unwrap().map(|o| format!("{o:#x}"))
}

#[tokio::test]
async fn ens_names_as_orvyn_ids() {
    support::test_env(&[("BSC_RPC_URL", &chain(false))]);
    unsafe { std::env::set_var("EVM_RPC_ETHEREUM", chain(true)) };
    let pool = support::shared_db().await;
    let person = |n: u32| format!("0x{n:040x}");
    let (ann, bob, cat) = (person(0xa1), person(0xb2), person(0xc3));
    let (key, other) = (PrivateKeySigner::random(), PrivateKeySigner::random());
    let (wallet, stranger) = (format!("{:#x}", key.address()), format!("{:#x}", other.address()));

    // ---------- who owns a name ----------
    set("alice", v2(&wallet));
    assert_eq!(owner("alice.eth").await.as_deref(), Some(wallet.as_str()));
    // ENSv1's record of an upgraded name is never used: it could name a past owner
    set("upgraded", Name { v1: Some(stranger.clone()), ..v2(&wallet) });
    assert_eq!(owner("upgraded.eth").await.as_deref(), Some(wallet.as_str()));
    set("upgraded", Name { status: 2, v1: Some(stranger.clone()), ..Default::default() });
    assert_eq!(owner("upgraded.eth").await, None);
    // not upgraded: ENSv1's owner, wrapped or not
    set("vitalik", v1(&wallet));
    assert_eq!(owner("vitalik.eth").await.as_deref(), Some(wallet.as_str()));
    set("wrapped", Name { wrapped: Some(wallet.clone()), ..v1(WRAPPER) });
    assert_eq!(owner("wrapped.eth").await.as_deref(), Some(wallet.as_str()));
    set("wrapped-expired", v1(WRAPPER));
    assert_eq!(owner("wrapped-expired.eth").await, None);
    set("v1-expired", Name { status: 1, ..Default::default() });
    assert_eq!(owner("v1-expired.eth").await, None);
    // available in ENSv2: whatever ENSv1 still says
    set("available", Name { v1: Some(stranger.clone()), ..Default::default() });
    assert_eq!((owner("available.eth").await, owner("never-existed.eth").await), (None, None));
    // ENS's own contracts aren't anyone's wallet
    for c in [GRAVEYARD, "0xab821ca676cf2e0790fa273526a165cfa86aeb64", "0x3cea18620883a69ed349b23328a3b6302598e51a"] {
        set("moving", v1(c));
        assert_eq!(owner("moving.eth").await, None, "{c}");
        set("moving", Name { wrapped: Some(c.into()), ..v1(WRAPPER) });
        assert_eq!(owner("moving.eth").await, None, "{c}, wrapped");
    }
    // upgraded halfway through reading it
    set("moving", Name { then: Some(2), ..v1(&stranger) });
    assert!(ens::owner("moving.eth").await.unwrap_err().message.contains("just changed"));

    // ---------- linking ----------
    let m = message(&ann, " Alice.ETH ").await;
    assert!(m.contains("ENS name: alice.eth") && m.contains(&format!("Held by: {wallet}")) && m.contains(&format!("Orvyn account: {ann}")), "{m}");
    assert!(agentid::link_person(&ann, "alice.eth", None, None).await.is_err(), "no signature");
    assert_eq!(agentid::link_person(&ann, "alice.eth", Some((&m, &sign(&other, &m))), None).await.unwrap_err().status(), 403, "another wallet's");
    assert!(agentid::link_person(&bob, "alice.eth", Some((&m, &sign(&key, &m))), None).await.is_err(), "it names Ann's account");
    set("second", v2(&wallet));
    assert!(agentid::link_person(&ann, "second.eth", Some((&m, &sign(&key, &m))), None).await.is_err(), "it's for alice.eth");
    let l = agentid::link_person(&ann, "alice.eth", Some((&m, &sign(&key, &m))), None).await.unwrap();
    assert_eq!((l.label.as_str(), agentid::full_name(&l.label).as_str()), ("alice.eth", "alice.eth"));
    assert!(agentid::link_person(&ann, "alice.eth", Some((&m, &sign(&key, &m))), None).await.unwrap_err().message.contains("already used"));
    assert!(link(&bob, "alice.eth", &key).await.unwrap_err().message.contains("already linked to another account"));

    // being signed in with that address isn't enough: a contract wallet can have someone else on Ethereum
    let safe = person(0x5afe);
    set("shared", v2(&safe));
    assert!(agentid::link_person(&safe, "shared.eth", None, None).await.is_err());
    BSC_ACCEPTS.store(true, Ordering::SeqCst);
    assert_eq!(link(&safe, "shared.eth", &other).await.unwrap_err().status(), 403, "its BNB Chain signers don't count");
    ETH_ACCEPTS.store(true, Ordering::SeqCst);
    link(&safe, "shared.eth", &other).await.expect("its Ethereum signers do");
    ETH_ACCEPTS.store(false, Ordering::SeqCst);
    BSC_ACCEPTS.store(false, Ordering::SeqCst);

    // no name is reserved: whoever holds one can link it
    set("orvyn", v2(&wallet));
    set("admin", v2(&wallet));
    for name in ["orvyn.eth", "admin.eth"] {
        assert_eq!(agentid::link_start(&bob, name).await.unwrap()["name"], name);
    }
    for (name, why) in [("pay.alice.eth", "Subnames"), ("аlice.eth", "other characters"), ("never-existed.eth", "doesn't have an owner")] {
        let e = agentid::link_start(&bob, name).await.unwrap_err();
        assert!(e.message.contains(why), "{name}: {}", e.message);
    }

    // ---------- alice.ai isn't alice.eth ----------
    AGENT_IDS.lock().unwrap().insert(format!("{:064x}", agentid::agent_id_token_id("alice")), bob.clone());
    agentid::link_person(&bob, "alice.ai", None, None).await.unwrap();
    assert_eq!((linked(&ann).await.as_deref(), linked(&bob).await.as_deref()), (Some("alice.eth"), Some("alice")));
    let mut names = agentid::names_of(&[ann.clone(), bob.clone()]).await.unwrap();
    names.sort();
    assert_eq!(names, [(ann.clone(), "alice.eth".to_string()), (bob.clone(), "alice.ai".to_string())]);
    for (who, handle) in [(&ann, "alice.eth"), (&bob, "alice")] {
        let p = arena::save_player(who, arena::PlayerUpdate { character: Some("rin"), car: None, paint: None }).await.unwrap();
        assert_eq!(p.handle, handle);
        // Social: joined with whatever is linked, nothing typed
        let subject = format!("user:{who}");
        assert_eq!(social::status(&subject).await.unwrap()["handle"], handle);
        assert_eq!(social::claim(&subject, "").await.unwrap().handle, handle);
        assert_eq!(social::member(&subject).await.unwrap().handle, handle);
    }
    let find = async |h: &str| social::profile_by_handle(h).await.unwrap().subject;
    assert_eq!((find("@alice.eth").await, find("@alice").await, find("alice.ai").await), (format!("user:{ann}"), format!("user:{bob}"), format!("user:{bob}")));
    let view = social::profile_view(&social::profile_by_handle("alice.eth").await.unwrap(), None).await.unwrap();
    assert_eq!(view["agentId"], "alice.eth");
    assert!(social::claim(&format!("user:{cat}"), "").await.unwrap_err().message.contains("Account page first"));
    assert!(social::claim(&format!("user:{cat}"), "alice.eth").await.is_err(), "not without its owner's signature");

    // a .eth beside the Agent ID: they go by the Agent ID until it's unlinked, then by the .eth
    link(&bob, "vitalik.eth", &key).await.unwrap();
    assert_eq!(linked(&bob).await.as_deref(), Some("alice"));
    agentid::unlink_person(&bob, Some("alice.ai")).await.unwrap();
    assert_eq!(linked(&bob).await.as_deref(), Some("vitalik.eth"));
    assert_eq!(social::member(&format!("user:{bob}")).await.unwrap().handle, "vitalik.eth", "their Social handle follows");

    // ---------- over time ----------
    let age = async || {
        sqlx::query("update agent_id_links set verified_at = now() - interval '2 hours'").execute(pool).await.unwrap();
        sqlx::query("update social_profiles set verified_at = now() - interval '3 days'").execute(pool).await.unwrap();
    };
    // upgraded to ENSv2 by the same wallet: still theirs, with nothing to do
    set("vitalik", Name { v1: Some(GRAVEYARD.into()), ..v2(&wallet) });
    age().await;
    agentid::recheck_people().await.unwrap();
    assert_eq!((linked(&ann).await.as_deref(), linked(&bob).await.as_deref()), (Some("alice.eth"), Some("vitalik.eth")));
    assert!(social::member(&format!("user:{bob}")).await.is_ok());
    // an outage changes nothing
    DOWN.store(true, Ordering::SeqCst);
    age().await;
    agentid::recheck_people().await.unwrap();
    assert_eq!(linked(&ann).await.as_deref(), Some("alice.eth"));
    assert!(social::member(&format!("user:{ann}")).await.is_ok());
    assert!(agentid::link_start(&cat, "second.eth").await.is_err());
    DOWN.store(false, Ordering::SeqCst);
    // moved to the wallet they sign in with, which hasn't signed for it: they link it again
    set("alice", v2(&ann));
    age().await;
    assert!(social::member(&format!("user:{ann}")).await.is_err());
    agentid::recheck_people().await.unwrap();
    assert_eq!(linked(&ann).await, None);
    // sold: the new owner can link it straight away, without waiting for a check
    set("vitalik", v2(&stranger));
    link(&cat, "vitalik.eth", &other).await.unwrap();
    assert_eq!((linked(&bob).await, linked(&cat).await.as_deref()), (None, Some("vitalik.eth")));
    let p = arena::save_player(&cat, arena::PlayerUpdate { character: Some("rin"), car: None, paint: None }).await.unwrap();
    assert_eq!(p.handle, "vitalik.eth");

    // an ENS name is an Orvyn ID, not an Agent ID: the owner's agents don't show it as one
    sqlx::query("insert into agents (id, name, symbol, handle, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ('bot', 'bot', 'T', 'bot', $1, 'x', 'x', 'x', 'x', $2, '{}', 'live')")
        .bind(&cat).bind(&wallet).execute(pool).await.unwrap();
    let bot: orvyn_core::db::Agent = sqlx::query_as("select * from agents where id = 'bot'").fetch_one(pool).await.unwrap();
    assert_eq!(agentid::owner_agent_id(&bot), None);
}
