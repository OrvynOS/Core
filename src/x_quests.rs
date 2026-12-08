//! X quests on Orvyn Points. A person connects their X account with X's own sign-in (OAuth 2.0 with
//! PKCE, read-only scopes), and Orvyn asks the X API, as them, whether they:
//!
//! - follow Orvyn's X account (`X_ORVYN_HANDLE`, @OrvynOS),
//! - reposted, quoted or liked a post the admin picked (`x_quest_posts`),
//! - posted about Orvyn (mentioning @OrvynOS or linking orvyn.cash) since connecting.
//!
//! What X confirms goes in `x_quest_done`, which points.rs turns into points. Refs carry the X
//! account or post, so one X account earns once however many Orvyn accounts it meets. Off until
//! `X_CLIENT_ID` is set. Orvyn never posts, follows or likes for anyone: the scopes only read.

use std::time::Duration;

use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::db::db;
use crate::error::{Error, Result};
use crate::secrets::{decrypt_secret, encrypt_secret, SecretKind};

const AUTHORIZE: &str = "https://x.com/i/oauth2/authorize";
const API: &str = "https://api.x.com/2";
const SCOPES: &str = "tweet.read users.read follows.read like.read offline.access";
const STATE_TTL_SECS: f64 = 900.0;

fn var(k: &str) -> Option<String> {
    std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Is X connected for this deployment (an X app's OAuth 2.0 client id)?
pub fn configured() -> bool {
    var("X_CLIENT_ID").is_some()
}

/// Orvyn's own X account, the one to follow (without the @).
pub fn handle() -> String {
    var("X_ORVYN_HANDLE").unwrap_or_else(|| "OrvynOS".into()).trim_start_matches('@').to_string()
}

fn redirect_uri() -> String {
    var("X_REDIRECT_URI").unwrap_or_else(|| format!("{}/api/points/x/callback", crate::binance::api_base()))
}

/// The Points page on the app, with `rest` (a query or anchor) after it.
pub fn points_url(rest: &str) -> String {
    app_url(&format!("/points{rest}"))
}

fn app_url(path: &str) -> String {
    let base = var("ORVYN_APP_URL").unwrap_or_else(|| "https://app.orvyn.cash".into());
    format!("{}{path}", base.trim_end_matches('/'))
}

fn x_error(m: impl Into<String>) -> Error {
    Error::unavailable(m.into())
}

/// The X post id in a link (`https://x.com/<user>/status/<id>`) or a bare id.
pub fn tweet_id(s: &str) -> Option<String> {
    let s = s.trim();
    let id = match s.find("/status/") {
        Some(i) => s[i + 8..].split(|c: char| !c.is_ascii_digit()).next().unwrap_or(""),
        None => s,
    };
    (id.len() >= 5 && id.len() <= 25 && id.chars().all(|c| c.is_ascii_digit())).then(|| id.to_string())
}

/// Does an X post count as being about Orvyn? It mentions the handle or links to orvyn.cash.
pub fn is_about_orvyn(tweet: &Value, handle: &str) -> bool {
    let text = tweet["text"].as_str().unwrap_or("").to_lowercase();
    let at = format!("@{}", handle.to_lowercase());
    let mentions = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '@')).any(|w| w == at)
        || tweet["entities"]["mentions"].as_array().is_some_and(|m| m.iter().any(|m| m["username"].as_str().is_some_and(|u| u.eq_ignore_ascii_case(handle))));
    let links = tweet["entities"]["urls"].as_array().is_some_and(|u| {
        u.iter().any(|u| {
            let url = u["expanded_url"].as_str().or(u["url"].as_str()).unwrap_or("").to_lowercase();
            let host = url.split("://").nth(1).unwrap_or(&url).split(['/', '?', '#']).next().unwrap_or("");
            host == "orvyn.cash" || host.ends_with(".orvyn.cash")
        })
    });
    mentions || links
}

/// Is it a repost (or quote) of `id`?
pub fn references(tweet: &Value, id: &str) -> bool {
    tweet["referenced_tweets"].as_array().is_some_and(|r| r.iter().any(|r| r["id"].as_str() == Some(id) && matches!(r["type"].as_str(), Some("retweeted") | Some("quoted"))))
}

fn is_repost(tweet: &Value) -> bool {
    tweet["referenced_tweets"].as_array().is_some_and(|r| r.iter().any(|r| r["type"].as_str() == Some("retweeted")))
}

/// Start connecting X: the URL of X's consent screen.
pub async fn start(account: &str) -> Result<String> {
    let Some(client_id) = var("X_CLIENT_ID") else { return Err(x_error("X quests aren't open yet.")) };
    let account = account.to_lowercase();
    let state = B64URL.encode(rand::random::<[u8; 24]>());
    let verifier = B64URL.encode(rand::random::<[u8; 32]>());
    sqlx::query("delete from x_oauth_states where expires_at < now()").execute(db()).await?;
    sqlx::query("insert into x_oauth_states (state, account_id, verifier_encrypted, expires_at) values ($1, $2, $3, now() + make_interval(secs => $4))")
        .bind(&state)
        .bind(&account)
        .bind(encrypt_secret(&verifier, &format!("x-state:{state}"), SecretKind::XToken)?)
        .bind(STATE_TTL_SECS)
        .execute(db())
        .await?;
    let mut url = url::Url::parse(AUTHORIZE).expect("X authorize URL");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &redirect_uri())
        .append_pair("scope", SCOPES)
        .append_pair("state", &state)
        .append_pair("code_challenge", &B64URL.encode(Sha256::digest(verifier.as_bytes())))
        .append_pair("code_challenge_method", "S256");
    Ok(url.to_string())
}

/// A token request to X: a confidential client (with `X_CLIENT_SECRET`) authenticates with Basic.
async fn token_request(form: &[(&str, &str)]) -> Result<Value> {
    let client_id = var("X_CLIENT_ID").ok_or_else(|| x_error("X quests aren't open yet."))?;
    let mut form: Vec<(&str, &str)> = form.to_vec();
    let mut req = crate::http::client().post(format!("{API}/oauth2/token")).timeout(Duration::from_secs(20));
    match var("X_CLIENT_SECRET") {
        Some(secret) => req = req.header("authorization", format!("Basic {}", B64.encode(format!("{client_id}:{secret}")))),
        None => form.push(("client_id", &client_id)),
    }
    let res = req.form(&form).send().await.map_err(|e| x_error(format!("X isn't reachable ({e})")))?;
    let ok = res.status().is_success();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    if !ok || body["access_token"].as_str().is_none() {
        let why = body["error_description"].as_str().or(body["error"].as_str()).unwrap_or("no access token");
        return Err(x_error(format!("X didn't grant access ({why})")));
    }
    Ok(body)
}

async fn get(path: &str, access: &str) -> Result<Value> {
    let res = crate::http::client()
        .get(format!("{API}{path}"))
        .bearer_auth(access)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| x_error(format!("X isn't reachable ({e})")))?;
    let status = res.status().as_u16();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    match status {
        200 => Ok(body),
        401 => Err(Error::unauthorized("X signed you out. Connect X again.")),
        429 => Err(Error::rate_limited("X is busy. Try again in a few minutes.")),
        _ => Err(x_error(format!("X said no ({})", body["detail"].as_str().or(body["title"].as_str()).unwrap_or("error")))),
    }
}

fn expiry(token: &Value) -> Option<DateTime<Utc>> {
    token["expires_in"].as_i64().map(|s| Utc::now() + chrono::Duration::seconds(s - 60))
}

async fn save_tokens(account: &str, token: &Value) -> Result<()> {
    let aad = format!("x:{account}");
    let access = encrypt_secret(token["access_token"].as_str().unwrap_or(""), &aad, SecretKind::XToken)?;
    let refresh = token["refresh_token"].as_str().map(|r| encrypt_secret(r, &aad, SecretKind::XToken)).transpose()?;
    sqlx::query("update x_links set access_token_encrypted = $2, refresh_token_encrypted = coalesce($3, refresh_token_encrypted), expires_at = $4 where account_id = $1")
        .bind(account)
        .bind(access)
        .bind(refresh)
        .bind(expiry(token))
        .execute(db())
        .await?;
    Ok(())
}

/// X sent the person back: exchange the code, read who they are, keep the link. Returns the
/// Orvyn page to send them to.
pub async fn finish(state: &str, code: &str) -> Result<String> {
    let row: Option<(String, String)> = sqlx::query_as("delete from x_oauth_states where state = $1 and expires_at > now() returning account_id, verifier_encrypted")
        .bind(state)
        .fetch_optional(db())
        .await?;
    let (account, verifier) = row.ok_or_else(|| Error::invalid("This X sign-in expired. Start again from Points."))?;
    let verifier = decrypt_secret(&verifier, &format!("x-state:{state}"), SecretKind::XToken)?;
    let redirect = redirect_uri();
    let token = token_request(&[("grant_type", "authorization_code"), ("code", code), ("redirect_uri", &redirect), ("code_verifier", &verifier)]).await?;
    let access = token["access_token"].as_str().unwrap_or("");
    let me = get("/users/me", access).await?;
    let (Some(xid), Some(username)) = (me["data"]["id"].as_str(), me["data"]["username"].as_str()) else {
        return Err(x_error("X didn't say which account this is."));
    };
    // one X account, one Orvyn account
    let other: Option<String> = sqlx::query_scalar("select account_id from x_links where x_user_id = $1 and account_id <> $2").bind(xid).bind(&account).fetch_optional(db()).await?;
    if other.is_some() {
        return Err(Error::conflict(format!("@{username} is already connected to another Orvyn account.")));
    }
    sqlx::query(
        "insert into x_links (account_id, x_user_id, username, name, access_token_encrypted) values ($1, $2, $3, $4, '')
         on conflict (account_id) do update set x_user_id = excluded.x_user_id, username = excluded.username, name = excluded.name, linked_at = case when x_links.x_user_id = excluded.x_user_id then x_links.linked_at else now() end, checked_at = null",
    )
    .bind(&account)
    .bind(xid)
    .bind(username)
    .bind(me["data"]["name"].as_str())
    .execute(db())
    .await?;
    save_tokens(&account, &token).await?;
    done(&account, "x", &format!("x:{xid}"), Utc::now()).await?;
    let _ = crate::points::award().await;
    Ok(points_url("?x=connected#points-x"))
}

async fn done(account: &str, kind: &str, r#ref: &str, at: DateTime<Utc>) -> Result<bool> {
    let n = sqlx::query("insert into x_quest_done (ref, account_id, kind, at) values ($1, $2, $3, $4) on conflict (ref) do nothing")
        .bind(r#ref)
        .bind(account)
        .bind(kind)
        .bind(at)
        .execute(db())
        .await?
        .rows_affected();
    Ok(n > 0)
}

type Link = (String, String, Option<String>, String, Option<String>, Option<DateTime<Utc>>, DateTime<Utc>);

async fn link(account: &str) -> Result<Option<Link>> {
    Ok(sqlx::query_as("select x_user_id, username, name, access_token_encrypted, refresh_token_encrypted, expires_at, linked_at from x_links where account_id = $1")
        .bind(account)
        .fetch_optional(db())
        .await?)
}

/// A working access token for the account, refreshed when it has run out.
async fn access_token(account: &str, l: &Link) -> Result<String> {
    let aad = format!("x:{account}");
    if l.5.is_none_or(|e| e > Utc::now()) && !l.3.is_empty() {
        return decrypt_secret(&l.3, &aad, SecretKind::XToken);
    }
    let Some(refresh) = &l.4 else { return Err(Error::unauthorized("X signed you out. Connect X again.")) };
    let refresh = decrypt_secret(refresh, &aad, SecretKind::XToken)?;
    let token = token_request(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)]).await.map_err(|_| Error::unauthorized("X signed you out. Connect X again."))?;
    save_tokens(account, &token).await?;
    Ok(token["access_token"].as_str().unwrap_or("").to_string())
}

/// The account's X quests: connected or not, and what's done.
pub async fn status(account: &str) -> Result<Value> {
    let account = account.to_lowercase();
    let l = link(&account).await?;
    let xid = l.as_ref().map(|l| l.0.clone()).unwrap_or_default();
    let posts: Vec<(String, String)> = sqlx::query_as("select tweet_id, label from x_quest_posts where active order by id desc").fetch_all(db()).await?;
    let refs: Vec<(String,)> = sqlx::query_as("select ref from x_quest_done where account_id = $1").bind(&account).fetch_all(db()).await?;
    let has = |r: &str| refs.iter().any(|(x,)| x == r);
    let h = handle();
    Ok(json!({
        "open": configured(),
        "handle": h,
        "followUrl": format!("https://x.com/intent/follow?screen_name={h}"),
        "linked": l.as_ref().map(|l| json!({ "username": l.1, "name": l.2, "since": crate::public::iso(l.6) })),
        "follow": !xid.is_empty() && has(&format!("xfollow:{xid}")),
        "posts": posts.iter().map(|(id, label)| json!({
            "id": id,
            "label": label,
            "url": format!("https://x.com/i/status/{id}"),
            "repostUrl": format!("https://x.com/intent/retweet?tweet_id={id}"),
            "done": !xid.is_empty() && has(&format!("xrepost:{id}:{xid}")),
        })).collect::<Vec<_>>(),
        "postsAbout": refs.iter().filter(|(r,)| r.starts_with("xpost:")).count(),
    }))
}

/// Ask X what the person has done, and record what counts. Returns the new status, plus what this
/// check found (`found`).
pub async fn check(account: &str) -> Result<Value> {
    let account = account.to_lowercase();
    let l = link(&account).await?.ok_or_else(|| Error::invalid("Connect X first."))?;
    let access = access_token(&account, &l).await?;
    let (xid, linked_at) = (l.0.clone(), l.6);
    let h = handle();
    let mut found: Vec<String> = Vec::new();

    // follows Orvyn: X tells the signed-in person their relation to an account
    let orvyn = get(&format!("/users/by/username/{h}?user.fields=connection_status"), &access).await?;
    let following = orvyn["data"]["connection_status"].as_array().is_some_and(|c| c.iter().any(|s| s.as_str() == Some("following")));
    if following && done(&account, "xfollow", &format!("xfollow:{xid}"), Utc::now()).await? {
        found.push(format!("You follow @{h}"));
    }

    // their recent posts (reposts and quotes included), and what they liked
    let tweets = get(&format!("/users/{xid}/tweets?max_results=100&tweet.fields=created_at,entities,referenced_tweets"), &access).await?;
    let tweets = tweets["data"].as_array().cloned().unwrap_or_default();
    let posts: Vec<(String,)> = sqlx::query_as("select tweet_id from x_quest_posts where active").fetch_all(db()).await?;
    let open: Vec<&String> = posts.iter().map(|(id,)| id).collect();
    let liked: Vec<String> = if open.is_empty() {
        Vec::new()
    } else {
        get(&format!("/users/{xid}/liked_tweets?max_results=100"), &access).await.map(|v| v["data"].as_array().map(|a| a.iter().filter_map(|t| t["id"].as_str().map(String::from)).collect()).unwrap_or_default()).unwrap_or_default()
    };
    for id in open {
        let yes = liked.iter().any(|l| l == id) || tweets.iter().any(|t| references(t, id));
        if yes && done(&account, "xrepost", &format!("xrepost:{id}:{xid}"), Utc::now()).await? {
            found.push("Reposted or liked our post".into());
        }
    }

    // their own posts about Orvyn, from a day before they connected (older ones don't count)
    let since = linked_at - chrono::Duration::days(1);
    for t in tweets.iter().filter(|t| !is_repost(t) && is_about_orvyn(t, &h)) {
        let at = t["created_at"].as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|d| d.with_timezone(&Utc));
        let (Some(id), Some(at)) = (t["id"].as_str(), at) else { continue };
        if at >= since && done(&account, "xpost", &format!("xpost:{id}"), at).await? {
            found.push("Posted about Orvyn".into());
        }
    }
    sqlx::query("update x_links set checked_at = now() where account_id = $1").bind(&account).execute(db()).await?;
    if !found.is_empty() {
        let _ = crate::points::award().await;
    }
    let mut s = status(&account).await?;
    s["found"] = json!(found);
    Ok(s)
}

/// Disconnect X. What it earned stays, and that X account can't earn again on another account.
pub async fn disconnect(account: &str) -> Result<bool> {
    Ok(sqlx::query("delete from x_links where account_id = $1").bind(account.to_lowercase()).execute(db()).await?.rows_affected() > 0)
}

/// The admin's list of posts to repost or like.
pub async fn admin_posts() -> Result<Value> {
    let rows: Vec<(i32, String, String, bool, DateTime<Utc>)> = sqlx::query_as("select id, tweet_id, label, active, created_at from x_quest_posts order by id desc").fetch_all(db()).await?;
    let counts: Vec<(String, i64)> = sqlx::query_as("select split_part(ref, ':', 2), count(*)::bigint from x_quest_done where kind = 'xrepost' group by 1").fetch_all(db()).await?;
    Ok(json!(rows
        .into_iter()
        .map(|(id, tweet, label, active, at)| json!({
            "id": id,
            "tweetId": tweet,
            "url": format!("https://x.com/i/status/{tweet}"),
            "label": label,
            "active": active,
            "createdAt": crate::public::iso(at),
            "done": counts.iter().find(|(t, _)| *t == tweet).map(|c| c.1).unwrap_or(0),
        }))
        .collect::<Vec<_>>()))
}

pub async fn add_post(link: &str, label: &str) -> Result<Value> {
    let id = tweet_id(link).ok_or_else(|| Error::invalid("Paste the post's link, like https://x.com/OrvynOS/status/123…"))?;
    let label = label.trim();
    let label = if label.is_empty() { "Repost or like our post" } else { label };
    if label.chars().count() > 80 {
        return Err(Error::invalid("Keep the label under 80 characters."));
    }
    sqlx::query("insert into x_quest_posts (tweet_id, label) values ($1, $2) on conflict (tweet_id) do update set label = excluded.label, active = true").bind(&id).bind(label).execute(db()).await?;
    admin_posts().await
}

pub async fn set_post_active(id: i32, active: bool) -> Result<Value> {
    sqlx::query("update x_quest_posts set active = $2 where id = $1").bind(id).bind(active).execute(db()).await?;
    admin_posts().await
}
