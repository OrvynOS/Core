//! An agent's ERC-8004 entry follows its handle, against the real registry on a local copy of BNB
//! Chain (nothing real is sent). Ignored by default. With Foundry:
//!   ANVIL=/path/to/anvil cargo test -p orvyn-core --test erc8004 -- --ignored --nocapture
mod support;

use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use orvyn_core::db::Agent;
use orvyn_core::erc8004::{agent_uri, follow_handle, is_agent_uri, mirror_to_erc8004};
use serde_json::json;

sol! {
    #[sol(rpc)]
    interface Registry {
        function setAgentURI(uint256 agentId, string newURI);
        function tokenURI(uint256 tokenId) view returns (string);
        function ownerOf(uint256 tokenId) view returns (address);
        function transferFrom(address from, address to, uint256 tokenId);
    }
}

#[test]
fn only_orvyns_own_addresses() {
    assert!(is_agent_uri(&agent_uri("nova")) && is_agent_uri("https://atlas-2.orvyn.cash/.well-known/agent-registration.json"));
    for bad in [
        "",
        "https://nova.orvyn.cash",
        "http://nova.orvyn.cash/.well-known/agent-registration.json",
        "https://nova.orvyn.cash/.well-known/agent-registration.json?x=1",
        "https://nova.orvyn.cash.evil.com/.well-known/agent-registration.json",
        "https://evil.com/.orvyn.cash/.well-known/agent-registration.json",
        "https://a.b.orvyn.cash/.well-known/agent-registration.json",
        "https://nova@evil.orvyn.cash/.well-known/agent-registration.json",
        "https://app.orvyn.cash/.well-known/agent-registration.json",
        "https://NOVA.orvyn.cash/.well-known/agent-registration.json",
        "https://.orvyn.cash/.well-known/agent-registration.json",
    ] {
        assert!(!is_agent_uri(bad), "{bad}");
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
async fn the_entry_follows_the_handle() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let rpc = format!("http://127.0.0.1:{port}");
    let fork = std::env::var("BSC_FORK_URL").unwrap_or_else(|_| "https://bsc-dataseed.bnbchain.org".into());
    let _anvil = Anvil(
        std::process::Command::new(std::env::var("ANVIL").unwrap_or_else(|_| "anvil".into()))
            .args(["--port", &port.to_string(), "--chain-id", "56", "--fork-url", &fork, "--silent"])
            .spawn()
            .expect("anvil (install Foundry, or set ANVIL)"),
    );
    let key = PrivateKeySigner::random();
    let wallet = format!("{:#x}", key.address());
    let p = ProviderBuilder::new().wallet(key.clone()).connect_http(rpc.parse().unwrap());
    for _ in 0..150 {
        if p.get_chain_id().await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let _: serde_json::Value = p.raw_request("anvil_setBalance".into(), (wallet.clone(), "0xde0b6b3a7640000")).await.unwrap();
    let key_hex = format!("0x{}", hex::encode(key.to_bytes()));
    unsafe { std::env::set_var("AGENT_PRIVATE_KEY", &key_hex) };
    support::test_env(&[("BSC_RPC_URL", &rpc), ("ERC8004_ENABLED", "true"), ("AGENT_PRIVATE_KEY", &key_hex)]);
    let db = support::shared_db().await;
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ('a', 'nova', 'Nova', 'NOVA', '0x00000000000000000000000000000000000000c3', 'x', 'x', 'x', 'x', $1, $2, 'live')")
        .bind(&wallet)
        .bind(json!({ "custody": "local", "accountAddress": wallet }))
        .execute(db)
        .await
        .unwrap();
    let agent = || async { sqlx::query_as::<_, Agent>("select * from agents where id = 'a'").fetch_one(db).await.unwrap() };

    // registered by the agent's own wallet, through its rules
    assert!(!follow_handle(&agent().await).await.unwrap(), "nothing to follow yet");
    let a = mirror_to_erc8004(agent().await).await.unwrap();
    assert_eq!(a.erc8004_error, None);
    let id: U256 = a.erc8004_agent_id.as_deref().expect("registered").parse().unwrap();
    let registry = Registry::new("0x8004A169FB4a3325136EB29fA0ceB6D2e539a432".parse::<Address>().unwrap(), &p);
    assert_eq!(registry.ownerOf(id).call().await.unwrap(), key.address());
    assert_eq!(registry.tokenURI(id).call().await.unwrap(), agent_uri("nova"));
    assert!(!follow_handle(&agent().await).await.unwrap(), "already right: nothing sent");

    // it gives up its handle: the entry follows, once
    sqlx::query("update agents set handle = 'nova1938'").execute(db).await.unwrap();
    assert!(follow_handle(&agent().await).await.unwrap());
    assert_eq!(registry.tokenURI(id).call().await.unwrap(), agent_uri("nova1938"));
    assert!(!follow_handle(&agent().await).await.unwrap());

    // an address its owner chose is left alone
    registry.setAgentURI(id, "https://example.com/me.json".into()).send().await.unwrap().get_receipt().await.unwrap();
    sqlx::query("update agents set handle = 'nova2000'").execute(db).await.unwrap();
    assert!(!follow_handle(&agent().await).await.unwrap());
    assert_eq!(registry.tokenURI(id).call().await.unwrap(), "https://example.com/me.json");

    // so is an entry the agent no longer owns
    registry.setAgentURI(id, agent_uri("nova")).send().await.unwrap().get_receipt().await.unwrap();
    let other: Address = "0x00000000000000000000000000000000000000d4".parse().unwrap();
    registry.transferFrom(key.address(), other, id).send().await.unwrap().get_receipt().await.unwrap();
    assert!(!follow_handle(&agent().await).await.unwrap());
    println!("ok: ERC-8004 entry #{id} followed its agent's handle");
}
