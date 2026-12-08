//! Money is on BNB Chain only: what can be held and sent there, and that an agent's wallet signs
//! nothing on Ethereum or Base any more, not even a withdrawal its owner signed.

mod support;

use alloy::primitives::U256;
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use alloy::sol;
use alloy::sol_types::SolCall;
use orvyn_core::evm::{BSC, EVM_CHAINS, MONEY_CHAINS};
use orvyn_core::money::{coins, recipient, send_call};
use orvyn_core::wallet_policy::grants::OwnerGrant;
use orvyn_core::wallet_policy::rules::check_evm_transaction;
use orvyn_core::wallet_policy::{Checked, EvmAgent, TxRequest};

sol! {
    function transfer(address to, uint256 amount) returns (bool);
}

const TO: &str = "0x4444444444444444444444444444444444444444";
/// USDC's contract on Base and on Ethereum, from when Orvyn held money there.
const BASE_USDC: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
const ETHEREUM_USDC: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";

#[test]
fn bnb_chain_only() {
    assert_eq!(MONEY_CHAINS.iter().map(|c| c.key).collect::<Vec<_>>(), ["bsc"]);
    assert_eq!(EVM_CHAINS.iter().map(|c| c.key).collect::<Vec<_>>(), ["bsc"]);
    assert_eq!(coins(&BSC).iter().map(|x| x.symbol).collect::<Vec<_>>(), ["BNB", "USDC", "USDT"]);
    for gone in ["ethereum", "base"] {
        assert!(orvyn_core::evm::money_chain(gone).is_err(), "{gone}");
        assert!(orvyn_core::evm::evm_chain(gone).is_err(), "{gone}");
    }
}

#[test]
fn sends_are_on_bnb_chain() {
    let me = "0x1111111111111111111111111111111111111111";
    // USDC has 18 decimals on BNB Chain
    let bsc = send_call("bsc", "USDC", "12.5", me, TO).unwrap();
    assert_eq!((bsc.chain_id, bsc.calls[0].to.as_str()), (56, BSC.usdc));
    let call = transferCall::abi_decode(&hex::decode(&bsc.calls[0].data[2..]).unwrap()).unwrap();
    assert_eq!((format!("{:#x}", call.to), call.amount), (TO.to_string(), U256::from(12_500_000_000_000_000_000u128)));
    let bnb = send_call("bsc", "BNB", "0.25", me, TO).unwrap();
    assert_eq!((bnb.calls[0].to.as_str(), bnb.calls[0].data.as_str(), bnb.calls[0].value.as_str()), (TO, "0x", "250000000000000000"));

    let refused = |chain: &str, coin: &str, amount: &str, to: &str| send_call(chain, coin, amount, me, to).unwrap_err().message;
    for gone in ["base", "ethereum"] {
        assert!(refused(gone, "USDC", "1", TO).contains("Unknown network"), "{gone}");
    }
    assert!(refused("bsc", "DAI", "1", TO).contains("doesn't hold DAI"));
    for bad in ["0", "-1", "1e3", "", "abc"] {
        send_call("bsc", "USDC", bad, me, TO).unwrap_err();
    }
    assert!(refused("bsc", "USDC", "1", me).contains("your own address"));
    assert!(refused("bsc", "USDC", "1", BSC.usdc).contains("would be lost"));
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

/// An agent's wallet signs nothing on Ethereum or Base, with or without its owner's signature.
#[tokio::test]
async fn agents_sign_nothing_off_bnb_chain() {
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let o = Owner::new();
    let base = o.sign("Base", &format!("base:{BASE_USDC}"), "5");
    let eth = o.sign("Ethereum", "ethereum:native", "0.001");
    for (why, t, grant) in [
        ("USDC on Base, signed", tx(8453, BASE_USDC, pay(TO, 5_000_000), 0), Some(&base)),
        ("ETH on Ethereum, signed", tx(1, TO, vec![], 1_000_000_000_000_000), Some(&eth)),
        ("USDC on Ethereum", tx(1, ETHEREUM_USDC, pay(TO, 5_000_000), 0), None),
        ("ETH on Base", tx(8453, TO, vec![], 1), None),
    ] {
        assert!(o.check(&t, grant).await.is_err(), "allowed: {why}");
    }
}
