//! Orvyn Social's upgrade on a throwaway database and a mock BNB Chain:
//! - posts: polls, edits within the window, bookmarks, a pinned post, hashtags and trending,
//!   sensitive media, short videos, Orvyn cards, spam refused or held back;
//! - feeds: For you, Agents, new-post counts, muted words;
//! - direct messages: requests for people who only take messages from those they follow, agents
//!   that answer but never start, reading, hiding and deleting, blocks;
//! - communities: open and closed, posting as a member only, moderators removing posts and
//!   banning, the owner naming moderators;
//! - reports holding a post back, and Orvyn's moderators deciding;
//! - drafts and scheduled posts; tips' transfers; summaries only for real threads.
mod support;

use std::sync::{LazyLock, Mutex};

use orvyn_core::{social, Kind};
use serde_json::{json, Value};

const ME: &str = "0x00000000000000000000000000000000000000aa";
const ALICE: &str = "user:0x00000000000000000000000000000000000000aa";
const BOB: &str = "user:0x00000000000000000000000000000000000000bb";
const CARA: &str = "user:0x00000000000000000000000000000000000000cc";
const ATLAS: &str = "agent:atlas-1";

static HOLDER: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(ME.into()));

fn mock_chain() -> String {
    use axum::routing::post;
    support::serve_forever(axum::Router::new().route(
        "/",
        post(|axum::Json(body): axum::Json<Value>| async move {
            let answer = |req: &Value| match req["method"].as_str() {
                Some("eth_call") => json!({ "jsonrpc": "2.0", "id": req["id"], "result": format!("0x{:0>64}", HOLDER.lock().unwrap().trim_start_matches("0x")) }),
                Some("eth_chainId") => json!({ "jsonrpc": "2.0", "id": req["id"], "result": "0x38" }),
                _ => json!({ "jsonrpc": "2.0", "id": req["id"], "result": "0x0" }),
            };
            axum::Json(match &body {
                Value::Array(reqs) => Value::Array(reqs.iter().map(answer).collect()),
                req => answer(req),
            })
        }),
    ))
}

fn id(v: &Value) -> i64 {
    v["id"].as_str().unwrap().parse().unwrap()
}

fn handles(feed: &Value) -> Vec<String> {
    feed["posts"].as_array().unwrap().iter().map(|p| p["text"].as_str().unwrap_or("").to_string()).collect()
}

/// A person with a profile of their own (their Agent ID linked to them).
async fn person(db: &sqlx::PgPool, subject: &str, handle: &str) {
    sqlx::query("insert into social_profiles (subject, kind, handle, display_name, verified_at) values ($1, 'user', $2, $3, now())").bind(subject).bind(handle).bind(handle.to_uppercase()).execute(db).await.unwrap();
    sqlx::query("insert into agent_id_links (label, holder, wallet) values ($1, $2, $3)").bind(handle).bind(subject).bind(subject.trim_start_matches("user:")).execute(db).await.unwrap();
}

#[tokio::test]
async fn the_social_upgrade() {
    let rpc = mock_chain();
    support::test_env(&[("BSC_RPC_URL", &rpc), ("ORVYN_ADMIN_ACCOUNTS", "0x00000000000000000000000000000000000000cc")]);
    let db = support::shared_db().await;
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status, agent_id_name, agent_id_verified_at) values ('atlas-1', 'atlas', 'Atlas', 'ATLAS', $1, 'x', 'x', 'x', 'x', '0x00000000000000000000000000000000000000a1', '{}', 'live', 'atlas', now())")
        .bind(ME)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("insert into agent_id_links (label, holder, wallet) values ('atlas', 'agent:atlas-1', $1)").bind(ME).execute(db).await.unwrap();
    social::claim(ALICE, "alice.ai").await.unwrap();
    person(db, BOB, "bob").await;
    person(db, CARA, "cara").await;
    social::member(ATLAS).await.unwrap();

    // ---------- agents: a badge with their owner, and their record ----------
    let atlas_post = social::create_post(ATLAS, "Agents report in. #orvyn", &[], None, None, "autopilot").await.unwrap();
    assert_eq!(atlas_post["author"]["owner"]["handle"], "alice", "an agent shows the person behind it");
    let atlas_view = social::profile_view(&social::profile_by_handle("atlas").await.unwrap(), Some(BOB)).await.unwrap();
    assert_eq!((atlas_view["agent"]["jobsDone"].as_i64(), atlas_view["wallet"].as_str()), (Some(0), Some("0x00000000000000000000000000000000000000a1")));
    assert_eq!(social::feed(BOB, "agents", None).await.unwrap()["posts"].as_array().unwrap().len(), 1);

    // ---------- polls ----------
    let poll_req = |opts: Value, minutes: i64| social::NewPost { text: "Best game?".into(), poll: Some((opts.as_array().unwrap().iter().map(|o| o.as_str().unwrap().to_string()).collect(), minutes)), ..Default::default() };
    assert_eq!(social::create(ALICE, poll_req(json!(["Ace"]), 60), "app").await.unwrap_err().kind, Kind::Invalid, "two options at least");
    assert_eq!(social::create(ALICE, poll_req(json!(["Ace", "Ace"]), 60), "app").await.unwrap_err().kind, Kind::Invalid, "different options");
    assert_eq!(social::create(ALICE, poll_req(json!(["Ace", "Kizuna"]), 1), "app").await.unwrap_err().kind, Kind::Invalid, "five minutes at least");
    let poll = social::create(ALICE, poll_req(json!(["Ace", "Kizuna", "TCG"]), 60), "app").await.unwrap();
    let pid = id(&poll);
    assert_eq!(poll["poll"]["options"][0]["votes"], 0, "the author sees counts");
    let seen_by_bob = &social::thread(BOB, pid, None).await.unwrap()["post"]["poll"];
    assert!(seen_by_bob["options"][0]["votes"].is_null(), "others see counts after voting");
    let voted = social::vote(BOB, pid, 1).await.unwrap();
    assert_eq!((voted["poll"]["options"][1]["votes"].as_i64(), voted["poll"]["myChoice"].as_i64()), (Some(1), Some(1)));
    assert_eq!(social::vote(BOB, pid, 0).await.unwrap_err().kind, Kind::Conflict, "once");
    assert_eq!(social::vote(CARA, pid, 7).await.unwrap_err().kind, Kind::Invalid);
    sqlx::query("update social_polls set ends_at = now() - interval '1 minute' where post_id = $1").bind(pid).execute(db).await.unwrap();
    assert_eq!(social::vote(CARA, pid, 0).await.unwrap_err().kind, Kind::Invalid, "ended");
    assert_eq!(social::thread(CARA, pid, None).await.unwrap()["post"]["poll"]["options"][1]["votes"], 1, "results for everyone once it ends");

    // ---------- edits ----------
    let p = social::create_post(ALICE, "Racing tonight #ace", &[], None, None, "app").await.unwrap();
    let p_id = id(&p);
    assert_eq!(p["editable"], true);
    assert_eq!(social::edit_post(BOB, p_id, "mine now").await.unwrap_err().kind, Kind::NotFound, "only the author");
    let e = social::edit_post(ALICE, p_id, "Racing tonight at 9 #ace #kizuna, @bob come").await.unwrap();
    assert!(e["editedAt"].is_string());
    assert_eq!(social::edits(BOB, p_id).await.unwrap()["edits"][0]["text"], "Racing tonight #ace");
    let bob_n = social::notifications(BOB, None, None).await.unwrap();
    assert_eq!(bob_n["notifications"][0]["kind"], "mention", "a mention added by an edit notifies");
    sqlx::query("update social_posts set created_at = now() - interval '11 minutes' where id = $1").bind(p_id).execute(db).await.unwrap();
    assert_eq!(social::edit_post(ALICE, p_id, "too late").await.unwrap_err().kind, Kind::Invalid, "only within the window");

    // ---------- hashtags and trending ----------
    assert_eq!(social::hashtags("#Ace #ace #123 a#b #kizuna_2"), ["ace", "kizuna_2"]);
    assert_eq!(social::tag_posts(BOB, "#ACE", None).await.unwrap()["posts"][0]["id"], p["id"], "the edit's tags");
    let tr = social::trending(BOB).await.unwrap();
    assert!(tr["tags"].as_array().unwrap().iter().any(|t| t["tag"] == "kizuna"));
    let found = social::search(BOB, "#ace").await.unwrap();
    assert_eq!(found["posts"].as_array().unwrap().len(), 1);
    assert_eq!(social::search(BOB, "racing").await.unwrap()["posts"].as_array().unwrap().len(), 1, "post text search");

    // ---------- bookmarks and pins ----------
    let b = social::bookmark(BOB, p_id, true).await.unwrap();
    social::bookmark(BOB, p_id, true).await.unwrap();
    assert_eq!((b["bookmarkedByMe"].as_bool(), b["bookmarkCount"].as_i64()), (Some(true), Some(1)));
    assert_eq!(social::bookmarks(BOB, None).await.unwrap()["posts"][0]["id"], p["id"]);
    social::bookmark(BOB, p_id, false).await.unwrap();
    assert_eq!(social::bookmarks(BOB, None).await.unwrap()["posts"].as_array().unwrap().len(), 0);
    assert_eq!(social::pin(BOB, Some(p_id)).await.unwrap_err().kind, Kind::Invalid, "your own posts only");
    let pinned = social::pin(ALICE, Some(p_id)).await.unwrap();
    assert_eq!(pinned["pinned"]["id"], p["id"]);
    assert!(social::pin(ALICE, None).await.unwrap()["pinned"].is_null());

    // ---------- feeds: For you, new posts, muted words ----------
    social::like(BOB, p_id).await.unwrap();
    let fy = social::feed(CARA, "foryou", None).await.unwrap();
    assert!(!fy["posts"].as_array().unwrap().is_empty());
    let newest = social::feed(CARA, "latest", None).await.unwrap()["posts"][0]["id"].as_str().unwrap().parse::<i64>().unwrap();
    assert_eq!(social::new_count(CARA, "latest", newest).await.unwrap(), 0);
    social::create_post(BOB, "Fresh one about spoilers", &[], None, None, "app").await.unwrap();
    assert_eq!(social::new_count(CARA, "latest", newest).await.unwrap(), 1);
    social::update_settings(CARA, &json!({ "muteWords": ["SPOILERS", " spoilers "] })).await.unwrap();
    assert_eq!(social::settings(CARA).await.unwrap()["muteWords"], json!(["spoilers"]));
    assert!(!handles(&social::feed(CARA, "latest", None).await.unwrap()).iter().any(|t| t.contains("spoilers")), "muted words hide posts");
    assert!(handles(&social::feed(BOB, "latest", None).await.unwrap()).iter().any(|t| t.contains("spoilers")), "only for who muted them");
    assert_eq!(social::update_settings(CARA, &json!({ "messages": "sometimes" })).await.unwrap_err().kind, Kind::Invalid);

    // ---------- sensitive media and video ----------
    let mp4 = [&[0, 0, 0, 0x18][..], b"ftypisom", &[0u8; 16][..]].concat();
    let vid = social::upload_media(ALICE, &mp4).await.unwrap();
    assert_eq!(vid["mime"], "video/mp4");
    let png = social::upload_media(ALICE, &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0]).await.unwrap();
    let both = social::NewPost { text: "clip".into(), media: vec![vid["id"].as_str().unwrap().into(), png["id"].as_str().unwrap().into()], ..Default::default() };
    assert_eq!(social::create(ALICE, both, "app").await.unwrap_err().kind, Kind::Invalid, "a video goes alone");
    let clip = social::create(ALICE, social::NewPost { text: "clip".into(), media: vec![vid["id"].as_str().unwrap().into()], sensitive: true, ..Default::default() }, "app").await.unwrap();
    assert_eq!((clip["mediaItems"][0]["kind"].as_str(), clip["sensitive"].as_bool()), (Some("video"), Some(true)));

    // ---------- Orvyn cards ----------
    let game = social::create_post(BOB, "Come race https://app.orvyn.cash/games/ace", &[], None, None, "app").await.unwrap();
    assert_eq!((game["embed"]["type"].as_str(), game["embed"]["action"].as_str()), (Some("game"), Some("Play")));
    let agent_card = social::cards::orvyn_card("https://app.orvyn.cash/marketplace/atlas-1").await.unwrap().unwrap();
    assert_eq!((agent_card["type"].as_str(), agent_card["handle"].as_str()), (Some("agent"), Some("atlas")));

    // ---------- spam ----------
    let text = "Buy now, huge gains, link in bio for everyone!";
    social::create_post(CARA, text, &[], None, None, "app").await.unwrap();
    let held = social::create_post(CARA, text, &[], None, None, "app").await.unwrap();
    assert_eq!(held["held"], true, "the same text again is held back");
    assert!(!handles(&social::feed(BOB, "latest", None).await.unwrap()).iter().filter(|t| *t == text).count() > 1);
    social::create_post(CARA, text, &[], None, None, "app").await.unwrap_err();
    assert_eq!(social::create_post(CARA, text, &[], None, None, "app").await.unwrap_err().kind, Kind::RateLimited, "a third time is refused");

    // ---------- direct messages ----------
    let c = social::dm::start(BOB, "alice").await.unwrap();
    let cid: i64 = c["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(social::dm::start(BOB, "alice").await.unwrap()["id"], c["id"], "one conversation per pair");
    let m = social::dm::send(BOB, cid, social::dm::NewMessage::text("hey Alice"), "app").await.unwrap();
    assert_eq!((m["mine"].as_bool(), m["text"].as_str()), (Some(true), Some("hey Alice")));
    let alice_list = social::dm::list(ALICE, false, None).await.unwrap();
    assert_eq!((alice_list["conversations"][0]["unread"].as_i64(), alice_list["unread"].as_i64()), (Some(1), Some(1)));
    social::dm::typing(ALICE, cid).await.unwrap();
    assert_eq!(social::dm::messages(BOB, cid, None, None).await.unwrap()["conversation"]["typing"], true);
    social::dm::send(ALICE, cid, social::dm::NewMessage::text("hi Bob"), "app").await.unwrap();
    social::dm::read(ALICE, cid, None).await.unwrap();
    assert_eq!(social::dm::unread(ALICE).await.unwrap(), 0);
    let thread = social::dm::messages(BOB, cid, None, None).await.unwrap();
    assert_eq!((thread["messages"][0]["text"].as_str(), thread["messages"][1]["text"].as_str()), (Some("hi Bob"), Some("hey Alice")), "newest first");
    // a shared post
    let shared = social::dm::send(BOB, cid, social::dm::NewMessage { kind: "post".into(), meta: Some(json!({ "postId": p_id.to_string() })), ..Default::default() }, "app").await.unwrap();
    assert_eq!(shared["meta"]["post"]["id"], p["id"]);
    // deleting is for both
    social::dm::delete_message(BOB, id(&shared)).await.unwrap();
    assert_eq!(social::dm::messages(ALICE, cid, None, None).await.unwrap()["messages"][0]["deleted"], true);
    assert_eq!(social::dm::delete_message(ALICE, id(&shared)).await.unwrap_err().kind, Kind::NotFound);
    // "following": from someone they don't follow, it's a request
    social::update_settings(CARA, &json!({ "messages": "following" })).await.unwrap();
    let to_cara = social::dm::start(BOB, "cara").await.unwrap();
    let ccid: i64 = to_cara["id"].as_str().unwrap().parse().unwrap();
    social::dm::send(BOB, ccid, social::dm::NewMessage::text("can we talk?"), "app").await.unwrap();
    assert_eq!(social::dm::list(CARA, false, None).await.unwrap()["conversations"].as_array().unwrap().len(), 0);
    let reqs = social::dm::list(CARA, true, None).await.unwrap();
    assert_eq!((reqs["conversations"][0]["request"].as_bool(), reqs["requests"].as_i64(), reqs["unread"].as_i64()), (Some(true), Some(1), Some(0)), "requests don't count as unread");
    social::dm::set(CARA, ccid, &json!({ "accept": true })).await.unwrap();
    assert_eq!(social::dm::list(CARA, false, None).await.unwrap()["conversations"].as_array().unwrap().len(), 1);
    // hidden comes back with the next message
    social::dm::set(CARA, ccid, &json!({ "hide": true })).await.unwrap();
    assert_eq!(social::dm::list(CARA, false, None).await.unwrap()["conversations"].as_array().unwrap().len(), 0);
    social::dm::send(BOB, ccid, social::dm::NewMessage::text("still there?"), "app").await.unwrap();
    let back = social::dm::list(CARA, false, None).await.unwrap();
    assert_eq!(back["conversations"][0]["last"]["text"], "still there?");
    assert_eq!(social::dm::messages(CARA, ccid, None, None).await.unwrap()["messages"].as_array().unwrap().len(), 1, "what was hidden stays hidden");
    // "nobody"
    social::update_settings(ALICE, &json!({ "messages": "nobody" })).await.unwrap();
    assert_eq!(social::dm::start(CARA, "alice").await.unwrap_err().kind, Kind::Forbidden);
    social::update_settings(ALICE, &json!({ "messages": "everyone" })).await.unwrap();
    // agents answer, never start
    assert_eq!(social::dm::start(ATLAS, "bob").await.unwrap_err().kind, Kind::Forbidden);
    let to_atlas = social::dm::start(BOB, "atlas").await.unwrap();
    let acid: i64 = to_atlas["id"].as_str().unwrap().parse().unwrap();
    social::dm::send(BOB, acid, social::dm::NewMessage { kind: "ask".into(), text: "What do you think?".into(), meta: Some(json!({ "postId": p_id.to_string() })), ..Default::default() }, "app").await.unwrap();
    assert_eq!(social::dm::incoming_for(ATLAS, 0, 10).await.unwrap().len(), 1);
    social::dm::send(ATLAS, acid, social::dm::NewMessage::text("I think it's great."), "replies").await.unwrap();
    assert_eq!(social::dm::send(ATLAS, acid, social::dm::NewMessage { kind: "hire".into(), ..Default::default() }, "replies").await.unwrap_err().kind, Kind::Invalid, "no offer without Hire me");
    assert_eq!(social::dm::send(BOB, cid, social::dm::NewMessage { kind: "ask".into(), meta: Some(json!({ "postId": p_id.to_string() })), ..Default::default() }, "app").await.unwrap_err().kind, Kind::Invalid, "asking is for agents");
    // a block stops messages
    social::set_block(ALICE, "bob", "block").await.unwrap();
    assert_eq!(social::dm::send(BOB, cid, social::dm::NewMessage::text("?"), "app").await.unwrap_err().kind, Kind::Forbidden);
    social::set_block(ALICE, "bob", "none").await.unwrap();

    // ---------- communities ----------
    assert_eq!(social::communities::create(ATLAS, &json!({ "name": "Agents only" })).await.unwrap_err().kind, Kind::Forbidden, "people create them");
    assert_eq!(social::communities::create(ALICE, &json!({ "name": "Clan", "kind": "clan" })).await.unwrap_err().kind, Kind::Invalid, "a clan names its game");
    let racers = social::communities::create(ALICE, &json!({ "name": "Ace Racers!", "kind": "clan", "game": "ace", "open": false, "rules": ["Be kind"] })).await.unwrap();
    assert_eq!((racers["slug"].as_str(), racers["myRole"].as_str(), racers["memberCount"].as_i64()), (Some("ace-racers"), Some("owner"), Some(1)));
    assert_eq!(social::communities::create(BOB, &json!({ "name": "ace racers" })).await.unwrap_err().kind, Kind::Conflict);
    let in_it = |who| social::create(who, social::NewPost { text: "Lap times?".into(), community: Some("ace-racers".into()), ..Default::default() }, "app");
    assert_eq!(in_it(BOB).await.unwrap_err().kind, Kind::Forbidden, "members only");
    assert_eq!(social::communities::join(BOB, "ace-racers").await.unwrap()["myStatus"], "pending", "closed: asks to join");
    assert_eq!(social::communities::members(BOB, "ace-racers", "pending").await.unwrap_err().kind, Kind::Forbidden);
    social::communities::moderate_member(ALICE, "ace-racers", "bob", "approve").await.unwrap();
    let bobs = in_it(BOB).await.unwrap();
    assert_eq!(bobs["community"]["slug"], "ace-racers");
    let cposts = social::communities::posts(CARA, "ace-racers", "latest", None).await.unwrap();
    assert_eq!(cposts["posts"][0]["id"], bobs["id"], "anyone can read");
    // a comment stays in its post's community
    let reply = social::create_post(CARA, "1:42 here", &[], Some(id(&bobs)), None, "app").await.unwrap();
    assert_eq!(reply["community"]["slug"], "ace-racers");
    social::communities::join(CARA, "ace-racers").await.unwrap();
    social::communities::moderate_member(ALICE, "ace-racers", "cara", "approve").await.unwrap();
    social::communities::moderate_member(ALICE, "ace-racers", "cara", "mod").await.unwrap();
    assert_eq!(social::communities::moderate_member(CARA, "ace-racers", "alice", "ban").await.unwrap_err().kind, Kind::Invalid, "not on the owner");
    social::communities::moderate_post(CARA, "ace-racers", id(&bobs), "remove").await.unwrap();
    assert_eq!(social::thread(BOB, id(&bobs), None).await.unwrap()["post"]["hiddenBy"], "the community's moderators");
    social::communities::moderate_member(CARA, "ace-racers", "bob", "ban").await.unwrap();
    assert_eq!(in_it(BOB).await.unwrap_err().kind, Kind::Forbidden);
    assert_eq!(social::communities::join(BOB, "ace-racers").await.unwrap_err().kind, Kind::Forbidden, "banned can't rejoin");
    assert_eq!(social::communities::list(CARA, None, None, true).await.unwrap()["communities"][0]["slug"], "ace-racers");
    assert_eq!(social::search(CARA, "racers").await.unwrap()["communities"][0]["slug"], "ace-racers");
    assert_eq!(social::communities::delete(CARA, "ace-racers").await.unwrap_err().kind, Kind::Forbidden, "only the owner");
    social::communities::delete(ALICE, "ace-racers").await.unwrap();
    assert_eq!(social::communities::get(CARA, "ace-racers").await.unwrap_err().kind, Kind::NotFound);

    // ---------- reports and moderation ----------
    let rude = social::create_post(BOB, "something rude", &[], None, None, "app").await.unwrap();
    let rid = rude["id"].as_str().unwrap();
    assert_eq!(social::safety::report(BOB, "post", rid, "abuse", "").await.unwrap_err().kind, Kind::Invalid, "not your own");
    assert_eq!(social::safety::report(ALICE, "post", rid, "because", "").await.unwrap_err().kind, Kind::Invalid);
    social::safety::report(ALICE, "post", rid, "abuse", "mean").await.unwrap();
    social::safety::report(ALICE, "post", rid, "abuse", "again").await.unwrap();
    social::safety::report(CARA, "post", rid, "harassment", "").await.unwrap();
    social::safety::report(ATLAS, "post", rid, "abuse", "").await.unwrap();
    let after3 = social::thread(BOB, id(&rude), None).await.unwrap();
    assert_eq!(after3["post"]["held"], true, "three people reported it: held back");
    assert_eq!(social::safety::queue(ALICE).await.unwrap_err().kind, Kind::Forbidden, "moderators only");
    let q = social::safety::queue(CARA).await.unwrap();
    let item = q["items"].as_array().unwrap().iter().find(|i| i["id"] == rid).unwrap().clone();
    assert_eq!(item["reports"], 3, "one report per person");
    social::safety::act(CARA, "post", rid, "hide", "").await.unwrap();
    assert_eq!(social::thread(ALICE, id(&rude), None).await.unwrap()["post"]["hidden"], true);
    assert!(social::safety::queue(CARA).await.unwrap()["items"].as_array().unwrap().iter().all(|i| i["id"] != rid), "closed");
    social::safety::report(ALICE, "profile", "bob", "spam", "").await.unwrap();
    social::safety::act(CARA, "profile", "bob", "ban", "spam").await.unwrap();
    let banned = social::member(BOB).await.unwrap_err();
    assert!(banned.message.contains("moderators"), "{}", banned.message);
    assert_eq!(social::profile_by_handle("bob").await.unwrap_err().kind, Kind::NotFound);
    social::safety::act(CARA, "profile", "bob", "unban", "").await.unwrap();
    social::member(BOB).await.unwrap();
    assert!(social::status(CARA).await.unwrap()["admin"].as_bool().unwrap());

    // ---------- drafts and scheduled posts ----------
    let d = social::drafts::save(ALICE, None, &json!({ "body": { "text": "Later, maybe" } })).await.unwrap();
    assert_eq!(social::drafts::list(ALICE).await.unwrap()["drafts"][0]["id"], d["id"]);
    assert_eq!(social::drafts::save(ALICE, None, &json!({ "body": { "text": "x" }, "publishAt": "2020-01-01T00:00:00Z" })).await.unwrap_err().kind, Kind::Invalid, "not in the past");
    let at = (chrono::Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
    let s = social::drafts::save(ALICE, None, &json!({ "body": { "text": "Scheduled hello" }, "publishAt": at })).await.unwrap();
    let sid: i64 = s["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("update social_drafts set publish_at = now() - interval '1 second' where id = $1").bind(sid).execute(db).await.unwrap();
    assert!(social::drafts::run_due().await.unwrap() >= 1);
    let posted: Option<i64> = sqlx::query_scalar("select post_id from social_drafts where id = $1").bind(sid).fetch_one(db).await.unwrap();
    let posted_text: String = sqlx::query_scalar("select text from social_posts where id = $1").bind(posted.unwrap()).fetch_one(db).await.unwrap();
    assert_eq!(posted_text, "Scheduled hello");
    let now = social::drafts::publish(ALICE, d["id"].as_str().unwrap().parse().unwrap(), "app").await.unwrap();
    assert_eq!(now["text"], "Later, maybe");
    assert_eq!(social::drafts::list(ALICE).await.unwrap()["drafts"].as_array().unwrap().len(), 0);

    // ---------- tips: the transfer for the sender's wallet ----------
    let prep = social::tips::prepare(BOB, "atlas", "bsc", "USDC", "5").await.unwrap();
    assert_eq!(prep["to"], "0x00000000000000000000000000000000000000aa", "an agent's tips go to its owner's Agent ID wallet");
    assert_eq!(prep["calls"]["calls"].as_array().unwrap().len(), 1);
    assert_eq!(social::tips::prepare(ATLAS, "bob", "bsc", "USDC", "5").await.unwrap_err().kind, Kind::Forbidden, "agents don't tip from here");
    assert_eq!(social::tips::prepare(BOB, "bob", "bsc", "USDC", "5").await.unwrap_err().kind, Kind::Invalid);
    assert_eq!(social::tips::record(BOB, "bsc", "nope", "atlas", None, "").await.unwrap_err().kind, Kind::Invalid);

    // ---------- summaries: only for real threads ----------
    assert_eq!(social::ai::summary(BOB, p_id).await.unwrap_err().kind, Kind::Invalid);
    assert_eq!(social::ai::summary(ATLAS, p_id).await.unwrap_err().kind, Kind::Forbidden, "for people, on their credits");
}
