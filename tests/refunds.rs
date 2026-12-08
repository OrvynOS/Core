//! Cancelling an Orvyn agent on a throwaway database: the refund window (3 days with an Orvyn-launcher
//! token or none, 24 hours with a four.meme or Flap token, from the first hosting payment), a refund of
//! every payment to whoever paid it when cancelled inside it, and only admins deciding refunds.
mod support;

use orvyn_core::db::Agent;
use orvyn_core::refunds;

async fn agent(id: &str) -> Agent {
    sqlx::query_as("select * from agents where id = $1").bind(id).fetch_one(orvyn_core::db::db()).await.unwrap()
}

#[tokio::test]
async fn cancel_inside_and_outside_the_window() {
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let (ann, payer, stranger) = ("0x00000000000000000000000000000000000000a1", "0x00000000000000000000000000000000000000a2", "0x00000000000000000000000000000000000000ff");
    for (id, launchpad, token, paid_hours_ago) in [("fresh", "orvyn", "", 30), ("meme", "fourmeme", "0x0000000000000000000000000000000000004444", 30), ("old", "none", "", 100)] {
        sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status, hosting_status, launchpad, token_address) values ($1, $1, $1, 'T', $2, 'x', 'x', 'x', 'x', '0x0000000000000000000000000000000000000b07', '{}', 'live', 'hosted', $3, nullif($4, ''))")
            .bind(id)
            .bind(ann)
            .bind(launchpad)
            .bind(token)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("insert into invoices (agent_id, payment_index, payer, token, symbol, amount, decimals, months, period_start, period_end, paid_at, block_number) values ($1, 0, $2, $3, 'USDT', '20000000000000000000', 18, 1, now(), now() + interval '30 days', now() - make_interval(hours => $4), '1')")
            .bind(id)
            .bind(payer)
            .bind(orvyn_core::evm::BSC.usdt)
            .bind(paid_hours_ago)
            .execute(db)
            .await
            .unwrap();
    }

    // the windows
    assert_eq!(refunds::window_hours(&agent("fresh").await), 72, "no token yet (Orvyn launcher chosen): 3 days");
    assert_eq!(refunds::window_hours(&agent("meme").await), 24, "a four.meme token: 24 hours");
    assert_eq!(refunds::window_hours(&agent("old").await), 72);
    let p = refunds::preview(&agent("fresh").await).await.unwrap();
    assert_eq!((p["refundable"].as_bool(), p["windowHours"].as_i64()), (Some(true), Some(72)));
    let p = refunds::preview(&agent("meme").await).await.unwrap();
    assert_eq!(p["refundable"].as_bool(), Some(false), "paid 30 hours ago, past a 24-hour window");

    // only its creator cancels it
    assert!(refunds::cancel(agent("fresh").await, stranger).await.is_err());
    // inside the window: it stops, and every payment comes back to whoever paid it
    let after = refunds::cancel(agent("fresh").await, ann).await.unwrap();
    assert!(after["cancelled"].is_string());
    assert_eq!(after["refund"]["status"], "pending");
    assert_eq!(after["refund"]["items"][0]["payer"], payer);
    assert_eq!(after["refund"]["items"][0]["amount"], "20000000000000000000");
    assert_eq!(agent("fresh").await.status, "cancelled");
    assert!(refunds::cancel(agent("fresh").await, ann).await.is_err(), "once");
    // after the window: cancelled, nothing to refund
    let after = refunds::cancel(agent("old").await, ann).await.unwrap();
    assert!(after["cancelled"].is_string() && after["refund"].is_null());

    // only admins see and decide refunds
    assert!(refunds::list(&format!("user:{ann}")).await.is_err());
    unsafe { std::env::set_var("ORVYN_ADMIN_ACCOUNTS", stranger) };
    // ORVYN_ADMIN_ACCOUNTS is read with the rest of the settings: the orvyn.ai holder is the other way in
    sqlx::query("insert into agent_id_links (label, holder, wallet, agentic) values ('orvyn', $1, $1, true)").bind(format!("user:{stranger}")).execute(db).await.unwrap();
    let admin = format!("user:{stranger}");
    let list = refunds::list(&admin).await.unwrap();
    let id = list["refunds"][0]["id"].as_i64().unwrap() as i32;
    assert!(refunds::decide(&admin, id, "maybe", None).await.is_err());
    let decided = refunds::decide(&admin, id, "paid", Some("sent from the registry")).await.unwrap();
    assert_eq!(decided["refunds"][0]["status"], "paid");
    assert!(refunds::decide(&admin, id, "declined", None).await.is_err(), "decided once");
}
