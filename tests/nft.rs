//! NFTs on Orvyn: Genesis's price curve matches the contract's, its metadata and artwork; collection
//! drafts and their metadata; calls only for the wallet holding the person's Agent ID; and the
//! events Orvyn reads (a collection, mints, transfers, a listing, a sale, an offer), shown in the
//! overview, the collection and the person's own NFTs, and earning points.
mod support;

use alloy::primitives::{Address, LogData, B256, U256};
use alloy::rpc::types::Log;
use alloy::sol_types::SolEvent;
use orvyn_core::nft::{self, INftCollection, INftLaunchpad, INftMarket};
use serde_json::{json, Value};

fn log(address: Address, data: LogData, n: u64) -> Log {
    Log {
        inner: alloy::primitives::Log { address, data },
        block_hash: None,
        block_number: Some(138_100_000 + n),
        block_timestamp: None,
        transaction_hash: Some(B256::from(U256::from(1000 + n))),
        transaction_index: Some(0),
        log_index: Some(n),
        removed: false,
    }
}

#[test]
fn genesis_prices_and_art() {
    assert_eq!(nft::genesis_price(1), U256::from(11u128 * 10u128.pow(18)));
    assert_eq!(nft::genesis_price(2), U256::from(55u128 * 10u128.pow(18)));
    assert_eq!(nft::genesis_price(1111), U256::from(48_851u128 * 10u128.pow(18)));
    assert_eq!(nft::genesis_cost(0, 2), U256::from(66u128 * 10u128.pow(18)));
    assert_eq!(nft::genesis_cost(2, 1), nft::genesis_price(3));
    assert_eq!(nft::genesis_cost(0, 1111), U256::from(27_142_841u128 * 10u128.pow(18)), "all of them");
    // the kit's metadata: names, the cast's own descriptions, traits
    // until the reveal (after mint-out), every token is the placeholder, with no traits
    let hidden = nft::genesis_meta(1).unwrap();
    assert_eq!((hidden["name"].as_str(), hidden["image"].as_str()), (Some("Orvyn Genesis #1"), Some(nft::GENESIS_UNREVEALED)));
    assert!(!hidden.to_string().contains("Akane"), "nothing about the art before the reveal");
    assert!(nft::genesis_meta(0).is_err() && nft::genesis_meta(1112).is_err());
    assert_eq!(nft::bnb_to_wei("0.05").unwrap(), U256::from(5u128 * 10u128.pow(16)));
    assert!(nft::bnb_to_wei("abc").is_err() && nft::bnb_to_wei("1.0000000000000000001").is_err());
}

#[test]
fn genesis_collection() {
    let meta = nft::genesis_collection_meta();
    assert_eq!((meta["name"].as_str(), meta["seller_fee_basis_points"].as_i64()), (Some("Orvyn Genesis"), Some(500)));
    assert!(meta["image"].as_str().unwrap().ends_with("/brand/genesis-logo.png"));
    assert!(meta["banner_image"].as_str().unwrap().contains("/brand/genesis-banner"));
}

#[tokio::test]
async fn collections_market_and_calls() {
    support::test_env(&[("BSC_RPC_URL", "http://127.0.0.1:9"), ("ORVYN_API_PUBLIC_URL", "https://api.orvyn.cash")]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let (person, wallet) = ("0x00000000000000000000000000000000000000a1", "0x00000000000000000000000000000000000000c1");
    let buyer = "0x00000000000000000000000000000000000000c2";

    // ---------- calls are for the wallet that holds the person's Agent ID ----------
    let create = json!({ "action": "create", "name": "Orbs", "symbol": "ORB", "image": "https://example.com/orb.png", "mode": "rising", "price": "0.01", "step": "0.002", "maxSupply": 100, "royaltyBps": 500, "minPoints": 300 });
    assert!(nft::call(person, &create).await.unwrap_err().message.contains("Agent ID"));
    sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ('kai', $1, $2, true)").bind(format!("user:{person}")).bind(wallet).execute(db).await.unwrap();
    let c = nft::call(person, &create).await.unwrap();
    assert_eq!(c["from"].as_str().unwrap().to_lowercase(), wallet);
    assert_eq!(c["to"].as_str().unwrap().to_lowercase(), format!("{:#x}", nft::launchpad().unwrap()));
    assert!(c["agenticWallet"]["preview"].as_str().unwrap().starts_with("baw contract-call preview --binanceChainId 56"));
    let draft = c["draft"].as_str().unwrap().to_string();
    assert_eq!(nft::draft_meta(&draft, 3).await.unwrap()["name"], "Orbs #3");
    for (bad, why) in [(json!({ "mode": "fixed", "price": "0" }), "fixed price needs"), (json!({ "mode": "free", "price": "1" }), "free collection"), (json!({ "mode": "rising", "step": "0" }), "rising price needs"), (json!({ "royaltyBps": 2000 }), "royaltyBps"), (json!({ "image": "http://x" }), "image")] {
        let mut b = create.clone();
        for (k, v) in bad.as_object().unwrap() {
            b[k] = v.clone();
        }
        assert!(nft::call(person, &b).await.unwrap_err().message.contains(why), "{why}");
    }

    // ---------- what Orvyn reads from the chain ----------
    let col: Address = "0x00000000000000000000000000000000000c0001".parse().unwrap();
    let (w, b): (Address, Address) = (wallet.parse().unwrap(), buyer.parse().unwrap());
    let created = INftLaunchpad::CollectionCreated { collection: col, creator: w, by: w, name: "Orbs".into(), symbol: "ORB".into(), maxSupply: 100, price: U256::from(10u64.pow(16)) };
    assert!(nft::ingest(&log(nft::launchpad().unwrap(), created.encode_log_data(), 1)).await.unwrap());
    let minted = INftCollection::Minted { to: w, firstId: U256::from(1), quantity: 2, paid: U256::from(22u64 * 10u64.pow(15)) };
    assert!(nft::ingest(&log(col, minted.encode_log_data(), 2)).await.unwrap());
    assert!(!nft::ingest(&log(col, minted.encode_log_data(), 2)).await.unwrap(), "once");
    for id in [1u64, 2] {
        let t = INftCollection::Transfer { from: Address::ZERO, to: w, tokenId: U256::from(id) };
        nft::ingest(&log(col, t.encode_log_data(), 2 + id)).await.unwrap();
    }
    let listed = INftMarket::Listed { id: U256::from(1), seller: w, nft: col, tokenId: U256::from(1), price: U256::from(10u64.pow(17)), expiresAt: 0 };
    nft::ingest(&log(nft::market().unwrap(), listed.encode_log_data(), 5)).await.unwrap();

    let o = nft::overview().await.unwrap();
    assert_eq!(o["genesis"]["name"], "Orvyn Genesis");
    assert_eq!((o["genesis"]["open"].as_bool(), o["genesis"]["minPoints"].as_i64()), (Some(false), Some(1000)), "closed until ORVYN is set");
    assert_eq!(o["collections"][0]["name"], "Orbs");
    assert_eq!(o["collections"][0]["image"], "https://example.com/orb.png", "from its draft");
    assert_eq!(o["collections"][0]["minted"], 2);
    assert_eq!(o["listings"].as_array().unwrap().len(), 1);
    let one = nft::items(&format!("{col:#x}"), "all", "id", 0, 10).await.unwrap();
    assert_eq!(one.as_array().unwrap().len(), 2);

    // buying builds a call with the listing's price
    let buy = nft::call(person, &json!({ "action": "buy", "id": 1 })).await.unwrap();
    assert_eq!(buy["value"], "100000000000000000");
    let sold = INftMarket::Sold { id: U256::from(1), buyer: b, seller: w, nft: col, tokenId: U256::from(1), price: U256::from(10u64.pow(17)), fee: U256::ZERO, royalty: U256::ZERO };
    nft::ingest(&log(nft::market().unwrap(), sold.encode_log_data(), 6)).await.unwrap();
    assert_eq!(nft::overview().await.unwrap()["listings"].as_array().unwrap().len(), 0, "sold");
    assert!(nft::call(person, &json!({ "action": "buy", "id": 1 })).await.is_err());
    let mine = nft::mine(person).await.unwrap();
    assert_eq!(mine["tokens"].as_array().unwrap().len(), 1, "one left after selling one");

    // an offer
    let offer = INftMarket::OfferMade { id: U256::from(1), buyer: b, nft: col, tokenId: U256::from(2), amount: U256::from(5u64 * 10u64.pow(16)), expiresAt: 0 };
    nft::ingest(&log(nft::market().unwrap(), offer.encode_log_data(), 7)).await.unwrap();
    assert_eq!(nft::collection(&format!("{col:#x}")).await.unwrap()["offers"][0]["amount"], "50000000000000000");

    // ---------- marketplace pages: stats, items, sweep, collection offers, outside collections ----------
    let market = nft::market().unwrap();
    // the buyer lists token 2 after it reaches them
    let t2 = INftCollection::Transfer { from: w, to: b, tokenId: U256::from(2) };
    nft::ingest(&log(col, t2.encode_log_data(), 8)).await.unwrap();
    let relist = INftMarket::Listed { id: U256::from(2), seller: b, nft: col, tokenId: U256::from(2), price: U256::from(2u64 * 10u64.pow(17)), expiresAt: 0 };
    nft::ingest(&log(market, relist.encode_log_data(), 9)).await.unwrap();
    let c2 = nft::collection(&format!("{col:#x}")).await.unwrap();
    assert_eq!(c2["stats"]["floor"], "200000000000000000", "floor: the cheapest live listing");
    assert_eq!(c2["stats"]["volume"], "100000000000000000", "volume: the one sale");
    assert_eq!(c2["stats"]["sales"], 1);
    assert_eq!(c2["activity"][0]["event"], "sale");
    let sweep = nft::call(person, &json!({ "action": "sweep", "collection": format!("{col:#x}"), "count": 5 })).await.unwrap();
    assert_eq!((sweep["value"].as_str(), sweep["listings"].as_array().unwrap().len()), (Some("200000000000000000"), 1), "the cheapest, paid together");
    assert!(nft::call(person, &json!({ "action": "sweep", "collection": format!("{col:#x}"), "maxPrice": "0.1" })).await.is_err(), "nothing at that price");
    let bulk = nft::call(person, &json!({ "action": "listMany", "items": [{ "collection": format!("{col:#x}"), "tokenId": "1", "price": "0.3" }] })).await.unwrap();
    assert!(bulk["what"].as_str().unwrap().contains("List 1 NFTs"));
    let co = INftMarket::CollectionOfferMade { id: U256::from(1), buyer: w, nft: col, price: U256::from(5u64 * 10u64.pow(16)), quantity: 2, expiresAt: 0 };
    nft::ingest(&log(market, co.encode_log_data(), 10)).await.unwrap();
    let accepted = INftMarket::CollectionOfferAccepted { id: U256::from(1), seller: b, buyer: w, nft: col, tokenId: U256::from(2), price: U256::from(5u64 * 10u64.pow(16)), fee: U256::ZERO, royalty: U256::ZERO };
    nft::ingest(&log(market, accepted.encode_log_data(), 11)).await.unwrap();
    assert!(!nft::ingest(&log(market, accepted.encode_log_data(), 11)).await.unwrap(), "once");
    let c3 = nft::collection(&format!("{col:#x}")).await.unwrap();
    assert_eq!(c3["collectionOffers"][0]["remaining"], 1);
    assert_eq!(c3["stats"]["bestOffer"], "50000000000000000");
    assert_eq!(c3["stats"]["floor"], Value::Null, "selling to the offer ended the listing");
    let items = nft::items(&format!("{col:#x}"), "all", "id", 0, 10).await.unwrap();
    assert_eq!(items.as_array().unwrap().len(), 2);
    let it = nft::item(&format!("{col:#x}"), "2").await.unwrap();
    assert_eq!(it["owner"].as_str().unwrap(), wallet, "bought back by the offer");
    assert_eq!(it["meta"]["image"], "https://example.com/orb.png", "a launchpad collection's own picture");
    // any ERC-721 can be listed: an outside collection shows up
    let outside: Address = "0x00000000000000000000000000000000000e0001".parse().unwrap();
    let ext = INftMarket::Listed { id: U256::from(3), seller: b, nft: outside, tokenId: U256::from(77), price: U256::from(10u64.pow(18)), expiresAt: 0 };
    nft::ingest(&log(market, ext.encode_log_data(), 12)).await.unwrap();
    let found = nft::collections_view(Some(&format!("{outside:#x}")), "new", 10).await.unwrap();
    assert_eq!(found[0]["kind"], "external");
    assert_eq!(found[0]["stats"]["listed"], 1);

    // ---------- an Orvyn launch naming an agent as creator is that agent's token ----------
    let agent_wallet = "0x00000000000000000000000000000000000000d7";
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status, launchpad) values ('kai-bot', 'kaibot', 'Kai Bot', 'KAI', $1, 'x', 'x', 'x', 'x', $2, '{}', 'live', 'orvyn')")
        .bind(person)
        .bind(agent_wallet)
        .execute(db)
        .await
        .unwrap();
    let token: Address = "0x00000000000000000000000000000000000a0001".parse().unwrap();
    let launched = orvyn_core::token_launcher::ILauncher::Launched {
        token,
        creator: agent_wallet.parse().unwrap(),
        launcher: w,
        pool: "0x00000000000000000000000000000000000b0001".parse().unwrap(),
        positionId: U256::from(7),
        sqrtPriceX96: alloy::primitives::U160::from(1u64 << 40),
        orvynPerTokenE18: U256::from(10u64.pow(15)),
    };
    assert!(orvyn_core::token_launcher::ingest(&log(orvyn_core::token_launcher::launcher().unwrap(), launched.encode_log_data(), 20)).await.unwrap());
    let a: (Option<String>, String, bool) = sqlx::query_as("select token_address, launchpad, graduated from agents where id = 'kai-bot'").fetch_one(db).await.unwrap();
    assert_eq!(a, (Some(format!("{token:#x}")), "orvyn".to_string(), true), "the agent's token, trading on PancakeSwap");
    assert!(!orvyn_core::launchpad::launches_itself("orvyn") && orvyn_core::launchpad::launches_itself("flap"));

    // ---------- points: making a collection, minting and selling ----------
    orvyn_core::points::award().await.unwrap();
    let kinds: Vec<(String, i64)> = sqlx::query_as("select kind, count(*) from points_ledger where account = $1 and kind in ('nft', 'collection') group by kind order by kind").bind(person).fetch_all(db).await.unwrap();
    assert_eq!(kinds, [("collection".to_string(), 1), ("nft".to_string(), 3)], "a mint, a sale and a buy");
    let launches = async || -> i64 { sqlx::query_scalar("select count(*) from points_ledger where kind = 'launch'").fetch_one(db).await.unwrap() };
    assert_eq!(launches().await, 0, "not before the agent's refund window has passed");
    // its first hosting payment, 4 days ago: an Orvyn-launcher token's window (3 days) is over
    sqlx::query("insert into invoices (agent_id, payment_index, payer, token, symbol, amount, decimals, months, period_start, period_end, paid_at, block_number) select 'kai-bot', 0, owner_account_id, $1, 'USDT', '20000000000000000000', 18, 1, now(), now() + interval '30 days', now() - interval '4 days', '1' from agents where id = 'kai-bot'")
        .bind(orvyn_core::evm::BSC.usdt)
        .execute(db)
        .await
        .unwrap();
    orvyn_core::points::award().await.unwrap();
    let points: Vec<i32> = sqlx::query_scalar("select points from points_ledger where kind = 'launch'").fetch_all(db).await.unwrap();
    assert_eq!(points, [250], "launching the agent's token earns its owner 250");
    let _: Value = json!(null);
}
