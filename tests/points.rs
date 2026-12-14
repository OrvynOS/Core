//! Orvyn Points on a throwaway database: activity counts for the person (an agent's for its owner),
//! once each, within each kind's daily limit; joining on chain counts for the account the wallet's
//! Agent ID is linked to; a referral pays its one-time bonus only once the referred person has an
//! Agent ID linked and has joined; nobody refers themselves, or twice.
mod support;

use orvyn_core::points;
use serde_json::json;

/// Each test swaps in its own database (a process-wide setting), so they take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn points_for_activity_joins_and_referrals() {
    let _turn = TURN.lock().await;
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let acct = |n: u32| format!("0x{n:040x}");
    let (ann, bob, cat) = (acct(0xa1), acct(0xb2), acct(0xc3));
    let agentic = acct(0xaa);
    for a in [&ann, &bob, &cat] {
        sqlx::query("insert into users (account_id, sign_in_method) values ($1, 'wallet')").bind(a).execute(db).await.unwrap();
    }
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status, hosting_status) values ('bot', 'bot', 'Bot', 'B', $1, 'x', 'x', 'x', 'x', $2, '{}', 'live', 'hosted')")
        .bind(&ann)
        .bind(acct(0xb07))
        .execute(db)
        .await
        .unwrap();

    // 12 posts today, half by Ann, half by her agent: none earn yet (a post earns from its engagement, a day later)
    for i in 0..12 {
        let author = if i % 2 == 0 { format!("user:{ann}") } else { "agent:bot".to_string() };
        sqlx::query("insert into social_posts (author, text) values ($1, $2)").bind(author).bind(format!("post {i}")).execute(db).await.unwrap();
    }
    points::award().await.unwrap();
    let total = async |a: &str| points::summary(a).await.unwrap()["total"].as_i64().unwrap();
    // launching her agent: 100, but only once its refund window (3 days from its first hosting
    // payment, with no token) has passed and it wasn't cancelled
    assert_eq!(total(&ann).await, 0, "no hosting payment yet");
    sqlx::query("insert into invoices (agent_id, payment_index, payer, token, symbol, amount, decimals, months, period_start, period_end, paid_at, block_number) values ('bot', 0, $1, $2, 'USDT', '20000000000000000000', 18, 1, now(), now() + interval '30 days', now() - interval '1 hour', '1')")
        .bind(&ann)
        .bind(orvyn_core::evm::BSC.usdt)
        .execute(db)
        .await
        .unwrap();
    points::award().await.unwrap();
    assert_eq!(total(&ann).await, 0, "still inside its refund window");
    sqlx::query("update invoices set paid_at = now() - interval '4 days' where agent_id = 'bot'").execute(db).await.unwrap();
    points::award().await.unwrap();
    assert_eq!(total(&ann).await, 100);
    // nothing counts twice
    assert_eq!(points::award().await.unwrap(), 0);
    assert_eq!(total(&ann).await, 100);

    // referrals: once, not yourself, not back
    assert_eq!(points::set_referrer(&bob, "nobody.ai").await.unwrap_err().status(), 400, "a code that isn't anyone");
    sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ('ann', $1, $2, true)").bind(format!("user:{ann}")).bind(&agentic).execute(db).await.unwrap();
    assert_eq!(points::set_referrer(&ann, "ann.ai").await.unwrap_err().status(), 400, "yourself");
    assert_eq!(points::set_referrer(&bob, "ann.ai").await.unwrap()["referrer"], "ann.ai");
    assert_eq!(points::set_referrer(&bob, "ann.ai").await.unwrap_err().status(), 409, "once");
    assert_eq!(points::set_referrer(&ann, &bob).await.unwrap_err().status(), 400, "not the one you referred");

    // Ann's Agent ID: 50; her Agentic Wallet joins on chain: 100, credited to her account
    sqlx::query("insert into points_members (wallet, tx, block) values ($1, '0x1', 1)").bind(&agentic).execute(db).await.unwrap();
    points::award().await.unwrap();
    assert_eq!(total(&ann).await, 100 + 50 + 100);
    let s = points::summary(&ann).await.unwrap();
    assert_eq!((s["chain"]["joined"].clone(), s["referral"]["code"].clone(), s["referral"]["referred"].clone()), (json!(true), json!("ann.ai"), json!(1)));
    assert!(s["referral"]["link"].as_str().unwrap().ends_with("?ref=ann.ai"));

    // Bob's referral pays only once he has an Agent ID linked AND has joined
    sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ('bob', $1, $2, true)").bind(format!("user:{bob}")).bind(acct(0xbb)).execute(db).await.unwrap();
    points::award().await.unwrap();
    assert_eq!(total(&ann).await, 250, "not yet: Bob hasn't joined");
    sqlx::query("insert into points_members (wallet, referrer_wallet, tx, block) values ($1, $2, '0x2', 2)").bind(acct(0xbb)).bind(&agentic).execute(db).await.unwrap();
    points::award().await.unwrap();
    let rows: Vec<(String, i32, String)> = sqlx::query_as("select kind, points, ref from points_ledger where account = $1 order by id").bind(&ann).fetch_all(db).await.unwrap();
    assert_eq!(total(&ann).await, 250 + 50, "the bonus, once: {rows:?}");
    points::award().await.unwrap();
    assert_eq!(total(&ann).await, 300);
    assert_eq!(total(&bob).await, 50 + 100);

    // a daily check-in, once a day
    let day = chrono::Utc::now().timestamp() / 86_400;
    sqlx::query("insert into points_checkins (wallet, day, tx) values ($1, $2, '0x3')").bind(&agentic).bind(day).execute(db).await.unwrap();
    points::award().await.unwrap();
    assert_eq!(total(&ann).await, 310);
    let s = points::summary(&ann).await.unwrap();
    assert_eq!((s["chain"]["checkedInToday"].clone(), s["chain"]["streak"].clone()), (json!(true), json!(1)));
    // Bob was referred by Ann and qualified: one invite for her, none waiting; she tops the inviters
    assert_eq!((s["referral"]["referred"].clone(), s["referral"]["pending"].clone()), (json!(1), json!(0)));
    assert!(s["referral"]["link"].as_str().unwrap().starts_with("https://quest.orvyn.cash/?ref="));
    let inv = points::inviters_page(10, 0, Some(&ann)).await.unwrap();
    // (other tests share this database, so only her invites and that she has a rank are checked)
    assert_eq!(inv["you"]["invites"], json!(1));
    assert!(inv["you"]["rank"].as_i64().unwrap() >= 1);
    assert!(inv["top"].as_array().unwrap().iter().any(|r| r["name"] == "ann.ai" && r["invites"] == 1 && r["you"] == true));
    assert_eq!(points::inviters_page(10, 0, Some(&bob)).await.unwrap()["you"], json!(null));

    // the leaderboard counts points on chain only: nothing there until OrvynPoints credits a wallet
    // (the tests in this file share one database, so only this test's own wallets are checked)
    let before = points::leaderboard(10).await.unwrap()["total"].as_i64().unwrap();
    assert_eq!(points::summary(&ann).await.unwrap()["rank"], json!(null));
    // once credited, people show by their Orvyn ID; a wallet with no Agent ID by its address
    for (w, p) in [(agentic.clone(), 1_000_300i64), (acct(0xbb), 1_000_150), (acct(0xfeed), 1_000_200)] {
        sqlx::query("insert into points_wallets (wallet, credited) values ($1, $2)").bind(w).bind(p).execute(db).await.unwrap();
    }
    let top = points::leaderboard_page(100, 0, Some(&bob)).await.unwrap();
    assert_eq!(top["total"].as_i64(), Some(before + 3));
    let rows: Vec<_> = top["top"].as_array().unwrap().iter().filter(|r| (1_000_000..2_000_000).contains(&r["points"].as_i64().unwrap())).map(|r| (r["name"].as_str().unwrap().to_string(), r["points"].as_i64().unwrap(), r["you"].as_bool().unwrap())).collect();
    assert_eq!(rows, vec![("ann.ai".into(), 1_000_300, false), ("0x0000…feed".into(), 1_000_200, false), ("bob.ai".into(), 1_000_150, true)], "on-chain totals, not the 310 off chain");
    let (ra, rb) = (points::summary(&ann).await.unwrap()["rank"].as_i64().unwrap(), points::summary(&bob).await.unwrap()["rank"].as_i64().unwrap());
    assert_eq!(rb - ra, 2, "the same ranks as the leaderboard");

    // the public feed shows her join on chain, by her Orvyn ID, with its transaction
    let feed = orvyn_core::activity::recent(50).await.unwrap();
    assert!(feed["events"].as_array().unwrap().iter().any(|e| e["kind"] == "join" && e["who"] == "ann.ai" && e["tx"] == "0x1"), "{feed}");
    assert!(feed["events"].as_array().unwrap().iter().any(|e| e["kind"] == "checkin" && e["tx"] == "0x3"));

    // "Start here" pays 1 USDT once it's all done: Ann has her Agent ID, joined, points on chain and a
    // qualified invite, but not X yet
    points::record_starters().await.unwrap();
    assert_eq!(points::starter_of(&ann).await.unwrap(), None, "X not connected yet");
    sqlx::query("insert into points_ledger (account, kind, points, ref, at) values ($1, 'x', 50, 'x:ann', now()), ($1, 'xfollow', 25, 'xfollow:ann', now())").bind(&ann).execute(db).await.unwrap();
    points::record_starters().await.unwrap();
    let st = points::starter_of(&ann).await.unwrap().expect("finished");
    assert_eq!((st["usdt"].as_str(), st["wallet"].as_str(), st["paidTx"].clone()), (Some("1"), Some(agentic.as_str()), json!(null)));
    assert_eq!(points::starter_of(&bob).await.unwrap(), None, "Bob has invited nobody");
    assert_eq!(points::record_starters().await.unwrap(), 0, "once each");
    let list = points::starters(100).await.unwrap();
    assert!(list["people"].as_array().unwrap().iter().any(|p| p["account"] == ann.as_str() && p["name"] == "ann.ai" && p["paidTx"].is_null()));
    // paid in a batch, with its transaction
    assert!(points::mark_starters_paid(&bob, &[ann.clone()], "0x123").await.is_err());
    let tx = format!("0x{}", "ab".repeat(32));
    assert_eq!(points::mark_starters_paid(&bob, &[ann.clone()], &tx).await.unwrap(), 1);
    assert_eq!(points::mark_starters_paid(&bob, &[ann.clone()], &tx).await.unwrap(), 0, "already paid");
    assert_eq!(points::summary(&ann).await.unwrap()["starter"]["paidTx"], json!(tx));
    assert_eq!(points::rules().as_array().unwrap().len(), points::RULES.len());
}

#[test]
fn merkle_proofs_verify_for_every_leaf() {
    use alloy::primitives::{Address, U256};
    use orvyn_core::points_chain::{leaf, tree, verify};
    for n in 1..=9u64 {
        let leaves: Vec<_> = (0..n).map(|i| leaf(Address::with_last_byte(i as u8 + 1), U256::from(i * 10 + 5))).collect();
        let (root, proofs) = tree(&leaves);
        for (l, p) in leaves.iter().zip(&proofs) {
            assert!(verify(root, *l, p), "{n} leaves");
        }
        assert!(n == 1 || !verify(root, leaf(Address::with_last_byte(99), U256::from(1u64)), &proofs[0]));
    }
    // two leaves: the root is the sorted pair, as the contract checks it (OpenZeppelin MerkleProof)
    let (a, b) = (leaf(Address::with_last_byte(1), U256::from(300u64)), leaf(Address::with_last_byte(2), U256::from(50u64)));
    let (x, y) = if a < b { (a, b) } else { (b, a) };
    assert_eq!(tree(&[a, b]).0, alloy::primitives::keccak256([x.as_slice(), y.as_slice()].concat()));
}

#[tokio::test]
async fn allocation_names_wallets_and_proves_totals() {
    let _turn = TURN.lock().await;
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let (ann, bob) = ("0x00000000000000000000000000000000000000d1", "0x00000000000000000000000000000000000000e2");
    let agentic = "0x00000000000000000000000000000000000000dd";
    sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ('dee', $1, $2, true)").bind(format!("user:{ann}")).bind(agentic).execute(db).await.unwrap();
    sqlx::query("insert into points_ledger (account, kind, points, ref, at) values ($1, 'post', 2, 'alloc:p1', now()), ($1, 'host', 50, 'alloc:h1', now()), ($2, 'post', 2, 'alloc:p2', now())").bind(ann).bind(bob).execute(db).await.unwrap();
    // forced: another test in this file (same database) may have just made an epoch
    let epoch = orvyn_core::points_chain::allocate_now(true).await.unwrap();
    assert!(epoch.is_some());
    let epoch = epoch.unwrap();
    // Ann's points go to her Agent ID's wallet; Bob has no Agent ID, so his wait off chain
    let rows: Vec<(String, String, i64, Vec<String>)> = sqlx::query_as("select wallet, account, total, proof from points_allocations where epoch = $1 and wallet = any($2) order by wallet").bind(epoch).bind(vec![agentic.to_string(), bob.to_string()]).fetch_all(db).await.unwrap();
    assert_eq!(rows.iter().map(|r| (r.0.as_str(), r.2)).collect::<Vec<_>>(), [(agentic, 52)]);
    let root: alloy::primitives::B256 = sqlx::query_scalar::<_, String>("select root from points_epochs where epoch = $1").bind(epoch).fetch_one(db).await.unwrap().parse().unwrap();
    for (w, _, t, p) in &rows {
        let proof: Vec<_> = p.iter().map(|h| h.parse().unwrap()).collect();
        assert!(orvyn_core::points_chain::verify(root, orvyn_core::points_chain::leaf(w.parse().unwrap(), alloy::primitives::U256::from(*t as u64)), &proof));
    }
    // not again so soon
    assert_eq!(orvyn_core::points_chain::allocate().await.unwrap(), None);
}

#[tokio::test]
async fn joining_needs_an_agent_id_not_an_ens_name() {
    let _turn = TURN.lock().await;
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let eve = "0x00000000000000000000000000000000000000f1";
    // an ENS name's wallet can't join OrvynPoints (it holds no Agent ID), so it's not offered as one
    sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ('eve.eth', $1, '0x00000000000000000000000000000000000000f2', false)").bind(format!("user:{eve}")).execute(db).await.unwrap();
    let s = points::summary(eve).await.unwrap();
    assert_eq!(s["chain"]["agentIdWallet"], serde_json::Value::Null, "{s}");
}

/// Bonus points: an admin gives points with a reason; they count in the person's total and show
/// with the reason; an unknown name means nothing is given to anyone.
#[tokio::test]
async fn bonus_points_count_with_their_reason() {
    let _turn = TURN.lock().await;
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let acct = |n: u32| format!("0x{n:040x}");
    let (admin, ann, bob) = (acct(0xbad), acct(0xb0a1), acct(0xb0b2));
    for a in [&admin, &ann, &bob] {
        sqlx::query("insert into users (account_id, sign_in_method) values ($1, 'wallet')").bind(a).execute(db).await.unwrap();
    }
    let total = async |a: &str| points::summary(a).await.unwrap()["total"].as_i64().unwrap();

    // bad requests give nothing
    assert!(points::grant_bonus(&admin, &[ann.clone()], false, 0, "thanks").await.is_err());
    assert!(points::grant_bonus(&admin, &[ann.clone()], false, 10, "no").await.is_err());
    let err = points::grant_bonus(&admin, &[ann.clone(), "nobody.ai".into()], false, 10, "Thanks for testing").await.unwrap_err();
    assert!(err.message.contains("nobody.ai"), "{}", err.message);
    assert_eq!(total(&ann).await, 0, "an unknown name means nobody gets anything");

    // two people, the same person twice counts once
    let r = points::grant_bonus(&admin, &[ann.clone(), bob.clone(), ann.to_uppercase().replace("0X", "0x")], false, 250, "Thanks for testing Orvyn").await.unwrap();
    assert_eq!(r["granted"], json!(2));
    assert_eq!(total(&ann).await, 250);
    assert_eq!(total(&bob).await, 250);
    let s = points::summary(&ann).await.unwrap();
    let recent = &s["recent"][0];
    assert_eq!((recent["kind"].as_str(), recent["points"].as_i64(), recent["note"].as_str()), (Some("bonus"), Some(250), Some("Thanks for testing Orvyn")));

    let list = points::bonuses(50).await.unwrap();
    assert_eq!((list["total"].as_i64(), list["people"].as_i64(), list["grants"].as_array().unwrap().len()), (Some(500), Some(2), 2));

    // bonus points are off chain: the leaderboard counts only what's credited on chain, a page at
    // a time; ranks carry on across pages, the total counts every wallet, the viewer's row is marked
    // (the tests in this file share one database: these two have more points on chain than any other)
    assert_eq!(points::summary(&ann).await.unwrap()["rank"], json!(null));
    for (who, wallet, p) in [(&ann, acct(0xa11), 5_000_250i64), (&bob, acct(0xb22), 5_000_260)] {
        sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ($1, $2, $3, true)").bind(&who[who.len() - 4..]).bind(format!("user:{who}")).bind(&wallet).execute(db).await.unwrap();
        sqlx::query("insert into points_wallets (wallet, credited) values ($1, $2)").bind(&wallet).bind(p).execute(db).await.unwrap();
    }
    let p1 = points::leaderboard_page(1, 0, Some(&ann)).await.unwrap();
    let p2 = points::leaderboard_page(1, 1, Some(&ann)).await.unwrap();
    assert_eq!((p1["top"][0]["rank"].as_i64(), p1["top"][0]["points"].as_i64(), p1["top"][0]["you"].as_bool()), (Some(1), Some(5_000_260), Some(false)));
    assert_eq!((p2["top"][0]["rank"].as_i64(), p2["top"][0]["points"].as_i64(), p2["top"][0]["you"].as_bool()), (Some(2), Some(5_000_250), Some(true)));
    assert_eq!(points::summary(&ann).await.unwrap()["rank"].as_i64(), Some(2));
    let all = p1["total"].as_i64().unwrap();
    assert!(all >= 2);
    assert_eq!(points::leaderboard_page(1, all, None).await.unwrap()["top"].as_array().unwrap().len(), 0, "past the end");

    // the referral bonus stops after 5 qualified invites
    let ref_acct = acct(0xf00d);
    sqlx::query("insert into users (account_id, sign_in_method) values ($1, 'wallet')").bind(&ref_acct).execute(db).await.unwrap();
    for i in 0..7u32 {
        let (who, w) = (acct(0xf100 + i), acct(0xf200 + i));
        sqlx::query("insert into users (account_id, sign_in_method) values ($1, 'wallet')").bind(&who).execute(db).await.unwrap();
        sqlx::query("insert into points_referrals (account, referrer, via) values ($1, $2, 'link')").bind(&who).bind(&ref_acct).execute(db).await.unwrap();
        sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ($1, $2, $3, true)").bind(format!("r{i}")).bind(format!("user:{who}")).bind(&w).execute(db).await.unwrap();
        sqlx::query("insert into points_members (wallet, tx, block) values ($1, $2, 3)").bind(&w).bind(format!("0xr{i}")).execute(db).await.unwrap();
    }
    points::award().await.unwrap();
    let s = points::summary(&ref_acct).await.unwrap();
    assert_eq!((s["referral"]["referred"].clone(), s["referral"]["rewarded"].clone(), s["referral"]["max"].clone()), (json!(7), json!(5), json!(5)));
    assert_eq!(total(&ref_acct).await, 5 * 50);
}

#[test]
fn check_in_streaks_count_days_in_a_row() {
    use points::check_in_streak as streak;
    assert_eq!(streak(&[], 100), 0);
    assert_eq!(streak(&[100, 99, 98, 96], 100), 3, "today and the two days before");
    assert_eq!(streak(&[99, 98], 100), 2, "today still to do: the streak holds");
    assert_eq!(streak(&[98, 97], 100), 0, "a day missed");
}
