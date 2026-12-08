//! X quests: reading post links, what counts as a post about Orvyn or a repost, and confirmed quests
//! turning into points once each (posts about Orvyn once a day), with the seeded post to repost.
mod support;

use orvyn_core::{points, x_quests};
use serde_json::json;

#[test]
fn reads_links_posts_and_reposts() {
    assert_eq!(x_quests::tweet_id("https://x.com/OrvynOS/status/2130329354647593361").as_deref(), Some("2130329354647593361"));
    assert_eq!(x_quests::tweet_id("https://twitter.com/a/status/2130329354647593361?s=20").as_deref(), Some("2130329354647593361"));
    assert_eq!(x_quests::tweet_id("2130329354647593361").as_deref(), Some("2130329354647593361"));
    assert_eq!(x_quests::tweet_id("https://x.com/OrvynOS"), None);

    let about = |t: serde_json::Value| x_quests::is_about_orvyn(&t, "OrvynOS");
    assert!(about(json!({ "text": "my agent runs on @orvynos now" })));
    assert!(about(json!({ "text": "look", "entities": { "urls": [{ "expanded_url": "https://app.orvyn.cash/agents/atlas" }] } })));
    assert!(about(json!({ "text": "x", "entities": { "urls": [{ "expanded_url": "https://orvyn.cash/?ref=ann" }] } })));
    assert!(!about(json!({ "text": "@OrvynOSfan hi" })));
    assert!(!about(json!({ "text": "x", "entities": { "urls": [{ "expanded_url": "https://notorvyn.cash/" }] } })));
    assert!(!about(json!({ "text": "orvyn is cool" })));

    let rt = json!({ "referenced_tweets": [{ "type": "retweeted", "id": "42000" }] });
    assert!(x_quests::references(&rt, "42000"));
    assert!(x_quests::references(&json!({ "referenced_tweets": [{ "type": "quoted", "id": "42000" }] }), "42000"));
    assert!(!x_quests::references(&json!({ "referenced_tweets": [{ "type": "replied_to", "id": "42000" }] }), "42000"));
    assert!(!x_quests::references(&rt, "42001"));
}

#[tokio::test]
async fn confirmed_x_quests_earn_points_once() {
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let pool = support::fresh_db().await;
    orvyn_core::db::use_database(pool);
    let db = orvyn_core::db::db();
    let ann = format!("0x{:040x}", 0xa1);
    sqlx::query("insert into users (account_id, sign_in_method) values ($1, 'wallet')").bind(&ann).execute(db).await.unwrap();

    // the posts from the migrations are the ones to repost
    let seeded: Vec<(String,)> = sqlx::query_as("select tweet_id from x_quest_posts where active").fetch_all(db).await.unwrap();
    assert_eq!(seeded.len(), 2);
    assert!(seeded.contains(&("2130329354647593361".to_string(),)) && seeded.contains(&("2130360193573937362".to_string(),)));

    let done = |r: &'static str, k: &'static str, at: &'static str| {
        let ann = ann.clone();
        async move {
            sqlx::query("insert into x_quest_done (ref, account_id, kind, at) values ($1, $2, $3, $4::timestamptz) on conflict do nothing").bind(r).bind(&ann).bind(k).bind(at).execute(orvyn_core::db::db()).await.unwrap();
        }
    };
    done("x:777", "x", "2026-12-08T10:00:00Z").await;
    done("xfollow:777", "xfollow", "2026-12-08T10:00:00Z").await;
    done("xrepost:2130329354647593361:777", "xrepost", "2026-12-08T10:00:00Z").await;
    // two posts about Orvyn the same day: one counts; the next day's counts too
    done("xpost:1001", "xpost", "2026-12-08T11:00:00Z").await;
    done("xpost:1002", "xpost", "2026-12-08T12:00:00Z").await;
    done("xpost:1003", "xpost", "2026-12-09T12:00:00Z").await;
    points::award().await.unwrap();
    points::award().await.unwrap();
    let s = points::summary(&ann).await.unwrap();
    assert_eq!(s["total"].as_i64(), Some(50 + 25 + 25 + 25 + 25), "{s}");

    // the status shows the seeded post, not yet linked
    let st = x_quests::status(&ann).await.unwrap();
    assert_eq!(st["handle"], "OrvynOS");
    assert_eq!(st["linked"], serde_json::Value::Null);
    assert_eq!(st["posts"][0]["id"], "2130360193573937362");
    assert_eq!(st["postsAbout"], 3);
}
