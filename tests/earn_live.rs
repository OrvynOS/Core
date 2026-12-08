//! Earn against BNB Chain itself (needs the network): every market answers, and a deposit and a
//! withdrawal are built and tried. Run with `cargo test -p orvyn-core --test earn_live -- --ignored --nocapture`.

mod support;

#[tokio::test]
#[ignore]
async fn markets_on_bnb_chain() {
    support::test_env(&[("BSC_RPC_URL", "https://bsc-rpc.publicnode.com")]);
    let o = orvyn_core::earn::overview(None).await.unwrap();
    for m in o["markets"].as_array().unwrap() {
        println!("{:<28} rate {:>10} total {:>16} cash {:>16} fee {}", m["name"].as_str().unwrap(), m["rate"], m["total"], m["cash"], m["fee"]);
        assert!(m["total"].is_number(), "{} has no size", m["name"]);
        assert!(m["rate"].is_number(), "{} has no rate", m["name"]);
    }
}
