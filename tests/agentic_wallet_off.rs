//! The Binance Agentic Wallet capability is switched off: Orvyn never starts a QR / pairing-code
//! sign-in for an agent (Binance's Agent ID rules), and says what to use instead.
mod support;

use orvyn_core::agentic_wallet as baw;
use orvyn_core::db::Agent;

#[tokio::test]
async fn connecting_an_agent_to_an_agentic_wallet_is_refused() {
    support::test_env(&[]);
    let db = support::shared_db().await;
    let owner = "0x3333333333333333333333333333333333333333";
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ('off-1', 'off-1', 'W', 'W', $1, 'x', 'x', 'x', 'x', '0x00000000000000000000000000000000000000b1', '{}', 'live') on conflict do nothing")
        .bind(owner)
        .execute(db)
        .await
        .unwrap();
    let agent: Agent = sqlx::query_as("select * from agents where id = 'off-1'").fetch_one(db).await.unwrap();
    let e = baw::start_connect(owner, &agent).await.unwrap_err();
    assert_eq!(e.message, baw::SWITCHED_OFF);
    let rows: i64 = sqlx::query_scalar("select count(*) from binance_wallet_sessions where agent_id = 'off-1'").fetch_one(db).await.unwrap();
    assert_eq!(rows, 0, "nothing is stored");
}
