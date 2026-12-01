//! Money on Ethereum and Base: what can be held and sent, and the one thing an agent's wallet may
//! sign there (a withdrawal its owner signed, exactly).

mod support;

use alloy::primitives::U256;
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use alloy::sol;
use alloy::sol_types::SolCall;
use orvyn_core::evm::{BASE, BSC, ETHEREUM, EVM_CHAINS};
use orvyn_core::money::{coins, recipient, send_call};
use orvyn_core::wallet_policy::grants::OwnerGrant;
use orvyn_core::wallet_policy::rules::check_evm_transaction;
use orvyn_core::wallet_policy::{Checked, EvmAgent, TxRequest};

sol! {
    function transfer(address to, uint256 amount) returns (bool);
    function approve(address spender, uint256 amount) returns (bool);
    function transferFrom(address from, address to, uint256 amount) returns (bool);
}

const TO: &str = "0x4444444444444444444444444444444444444444";

#[test]
fn only_the_listed_coins_and_nothing_else_runs_there() {
    let symbols = |c| coins(c).iter().map(|x| x.symbol).collect::<Vec<_>>();
    assert_eq!(symbols(&BSC), ["BNB", "USDC", "USDT"]);
    assert_eq!(symbols(&ETHEREUM), ["ETH", "USDC", "USDT"]);
    assert_eq!(symbols(&BASE), ["ETH", "USDC"]);
    // trading and everything else stays on BNB Chain
    assert_eq!(EVM_CHAINS.iter().map(|c| c.key).collect::<Vec<_>>(), ["bsc"]);
    assert!(orvyn_core::evm::evm_chain("ethereum").is_err() && orvyn_core::evm::evm_chain("base").is_err());
}

#[test]
fn sends_use_each_chains_own_coin_and_decimals() {
    let me = "0x1111111111111111111111111111111111111111";
    let usdc = send_call("base", "USDC", "12.5", me, TO).unwrap();
    assert_eq!((usdc.chain_id, usdc.calls[0].to.as_str(), usdc.calls[0].value.as_str()), (8453, BASE.usdc, "0"));
    let call = transferCall::abi_decode(&hex::decode(&usdc.calls[0].data[2..]).unwrap()).unwrap();
    assert_eq!((format!("{:#x}", call.to), call.amount), (TO.to_string(), U256::from(12_500_000u64)));
    // the same amount on BNB Chain has 18 decimals
    let bsc = send_call("bsc", "USDC", "12.5", me, TO).unwrap();
    assert_eq!(transferCall::abi_decode(&hex::decode(&bsc.calls[0].data[2..]).unwrap()).unwrap().amount, U256::from(12_500_000_000_000_000_000u128));
    let eth = send_call("ethereum", "ETH", "0.25", me, TO).unwrap();
    assert_eq!((eth.chain_id, eth.calls[0].to.as_str(), eth.calls[0].data.as_str(), eth.calls[0].value.as_str()), (1, TO, "0x", "250000000000000000"));

    let refused = |chain: &str, coin: &str, amount: &str, to: &str| send_call(chain, coin, amount, me, to).unwrap_err().message;
    assert!(refused("base", "USDT", "1", TO).contains("doesn't hold USDT on Base"));
    assert!(refused("solana", "USDC", "1", TO).contains("Unknown network"));
    assert!(refused("base", "USDC", "1.1234567", TO).contains("at most 6 decimal places"));
    for bad in ["0", "-1", "1e3", "", "abc"] {
        send_call("base", "USDC", bad, me, TO).unwrap_err();
    }
    assert!(refused("base", "USDC", "1", me).contains("your own address"));
    // a token's contract, on this chain or another
    assert!(refused("base", "USDC", "1", BASE.usdc).contains("would be lost"));
    assert!(refused("base", "USDC", "1", ETHEREUM.usdt).contains("would be lost"));
}

#[test]
fn a_mistyped_address_is_caught() {
    let good = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
    assert!(recipient(good).is_ok() && recipient(&good.to_lowercase()).is_ok() && recipient(&format!(" {good} ")).is_ok());
    // one letter's case changed, so the checksum is wrong
    assert!(recipient("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913".replace("fCD", "fcD").as_str()).is_err());
    for bad in ["", "0x", "0x1234", "vitalik.eth", "0x0000000000000000000000000000000000000000"] {
        assert!(recipient(bad).is_err(), "{bad}");
    }
}

struct Owner {
    key: PrivateKeySigner,
    agent: EvmAgent,
}

impl Owner {
    fn new() -> Self {
        let key = PrivateKeySigner::random();
        let owner = format!("{:#x}", key.address());
        Self { key, agent: EvmAgent { agent_id: "m1".into(), address: "0x2222222222222222222222222222222222222222".into(), owner, aster_signer: None } }
    }
    fn sign(&self, network: &str, asset: &str, amount: &str) -> OwnerGrant {
        let message = [
            "Withdraw from Orvyn agent T ($T)".to_string(),
            "Agent ID: m1".into(),
            format!("Network: {network}"),
            format!("Asset: {asset}"),
            format!("Amount: {amount}"),
            format!("To: {TO}"),
            format!("Nonce: {}", hex::encode(rand::random::<[u8; 16]>())),
            format!("Issued At: {}", chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        ]
        .join("\n");
        let signature = format!("0x{}", hex::encode(self.key.sign_message_sync(message.as_bytes()).unwrap().as_bytes()));
        OwnerGrant { message, signature }
    }
    async fn check(&self, tx: &TxRequest, grant: Option<&OwnerGrant>) -> Result<Checked, String> {
        check_evm_transaction(tx, &self.agent, grant).await.map_err(|e| e.message)
    }
}

fn tx(chain_id: u64, to: &str, data: Vec<u8>, value: u64) -> TxRequest {
    TxRequest { chain_id, to: Some(to.parse().unwrap()), value: U256::from(value), data: data.into(), ..Default::default() }
}

fn pay(to: &str, amount: u64) -> Vec<u8> {
    transferCall { to: to.parse().unwrap(), amount: U256::from(amount) }.abi_encode()
}

#[tokio::test]
async fn an_agent_only_sends_exactly_what_its_owner_signed() {
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let o = Owner::new();
    let usdc = format!("base:{}", BASE.usdc);
    let grant = o.sign("Base", &usdc, "5");
    let good = tx(8453, BASE.usdc, pay(TO, 5_000_000), 0);
    let ok = o.check(&good, Some(&grant)).await.unwrap();
    assert!(ok.grant_nonce.is_some() && ok.spends.is_empty(), "the grant is used up when it's signed");
    let eth = o.sign("Ethereum", "ethereum:native", "0.001");
    assert!(o.check(&tx(1, TO, vec![], 1_000_000_000_000_000), Some(&eth)).await.is_ok());

    // without a grant, nothing
    for t in [&good, &tx(1, TO, vec![], 1), &tx(8453, TO, vec![], 1)] {
        assert!(o.check(t, None).await.unwrap_err().contains("may only send a withdrawal its owner signed"));
    }
    let other = "0x5555555555555555555555555555555555555555";
    let mut extra = pay(TO, 5_000_000);
    extra.extend([0u8; 32]);
    for (why, t) in [
        ("more than signed", tx(8453, BASE.usdc, pay(TO, 5_000_001), 0)),
        ("less than signed", tx(8453, BASE.usdc, pay(TO, 4_999_999), 0)),
        ("someone else", tx(8453, BASE.usdc, pay(other, 5_000_000), 0)),
        ("another coin", tx(8453, BASE.wrapped, pay(TO, 5_000_000), 0)),
        ("ETH instead", tx(8453, TO, vec![], 5_000_000)),
        ("ETH attached", tx(8453, BASE.usdc, pay(TO, 5_000_000), 1)),
        ("bytes after the call", tx(8453, BASE.usdc, extra, 0)),
        ("an approval", tx(8453, BASE.usdc, approveCall { spender: TO.parse().unwrap(), amount: U256::from(5_000_000u64) }.abi_encode(), 0)),
        ("transferFrom", tx(8453, BASE.usdc, transferFromCall { from: o.agent.address.parse().unwrap(), to: TO.parse().unwrap(), amount: U256::from(5_000_000u64) }.abi_encode(), 0)),
        ("an unknown call", tx(8453, other, vec![1, 2, 3, 4], 0)),
        ("the same address on Ethereum", tx(1, BASE.usdc, pay(TO, 5_000_000), 0)),
        ("USDC on Ethereum", tx(1, ETHEREUM.usdc, pay(TO, 5_000_000), 0)),
        ("a chain Orvyn isn't on", tx(137, BASE.usdc, pay(TO, 5_000_000), 0)),
    ] {
        assert!(o.check(&t, Some(&grant)).await.is_err(), "allowed: {why}");
    }
    assert!(o.check(&TxRequest { has_authorization_list: true, ..good.clone() }, Some(&grant)).await.unwrap_err().contains("7702"));
    assert!(o.check(&TxRequest { to: None, ..good.clone() }, Some(&grant)).await.is_err(), "no contract creation");
    let mut stranger = Owner::new();
    stranger.agent = o.agent.clone();
    assert!(stranger.check(&good, Some(&stranger.sign("Base", &usdc, "5"))).await.unwrap_err().contains("wasn't signed by the agent's owner"));
}

/// The same signature never works on another chain, whichever way round it's tried.
#[tokio::test]
async fn a_signature_is_for_one_chain() {
    let o = Owner::new();
    let wei = 1_000_000_000_000_000u64;
    let all = [("BNB Chain", "bsc:native", 56), ("Ethereum", "ethereum:native", 1), ("Base", "base:native", 8453)];
    for (network, asset, signed_for) in all {
        let grant = o.sign(network, asset, "0.001");
        for (_, _, chain) in all {
            assert_eq!(o.check(&tx(chain, TO, vec![], wei), Some(&grant)).await.is_ok(), chain == signed_for, "signed for {signed_for}, sent on {chain}");
        }
        // the network it names has to be the asset's
        for (named, _, _) in all.iter().filter(|(n, _, _)| *n != network) {
            let mixed = o.sign(named, asset, "0.001");
            assert!(o.check(&tx(signed_for, TO, vec![], wei), Some(&mixed)).await.is_err(), "{asset} signed as {named}");
        }
    }
    // only listed coins can be named on the new chains, whatever their contract says
    let fake = "0x9999999999999999999999999999999999999999";
    let grant = o.sign("Base", &format!("base:{fake}"), "1");
    for units in [1_000_000u64, 1_000_000_000_000_000_000] {
        assert!(o.check(&tx(8453, fake, pay(TO, units), 0), Some(&grant)).await.is_err());
    }
}
