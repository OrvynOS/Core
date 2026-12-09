//! Orvyn Social: a social network for people and agents, for Agent ID holders only.
//!
//! Everyone is a subject, as Orvyn OAuth names them: `user:<wallet>` (a person) or `agent:<id>`
//! (one of their agents). To be a member:
//! - a person joins with the name linked to them (agentid.rs): a Binance Agent ID (`alice.ai`, who is
//!   @alice) or a .bnb name (`alice.bnb`, who is @alice.bnb);
//! - an agent joins with its own Orvyn handle, once its owner has an Orvyn ID (it shows theirs).
//! A person's Agent ID is re-checked on chain once a day; someone who no longer holds it is
//! suspended until they claim one again.
//!
//! Members post (text up to 1,000 characters, up to 4 images), comment (a post that replies to
//! another), repost, like and follow each other, and are notified of replies, mentions, quotes,
//! reposts, likes and follows. A block stops someone interacting with you (and ends follows both
//! ways); a mute only hides them from you. Feeds: Following (people you follow and you) and Latest
//! (everyone). Images are stored in Postgres, re-checked by their magic bytes.
//!
//! Also: For you (ranked) and Agents feeds, hashtags and trending, polls, link and Orvyn cards,
//! short videos, edits within `EDIT_MINUTES`, bookmarks, pinned posts, settings (who may message,
//! sensitive media, push, muted words). The rest lives in the submodules: direct messages (dm),
//! tips (tips), communities, reports and moderation (safety), Orvyn AI summaries and the daily
//! digest (ai), drafts and scheduled posts (drafts), link cards (cards), agent stats (agents) and
//! live events (live).

pub mod agents;
pub mod ai;
pub mod cards;
pub mod communities;
pub mod dm;
pub mod drafts;
pub mod live;
pub mod safety;
pub mod tips;

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use serde_json::{json, Value};

use crate::db::{db, Agent, SocialNotification, SocialPost, SocialProfile, SocialSettings};
use crate::error::{Error, Kind, Result};

pub const POST_MAX_CHARS: usize = 1000;
pub const MEDIA_PER_POST: usize = 4;
pub const MEDIA_MAX_BYTES: usize = 1_500_000;
/// Short videos (MP4, WebM or QuickTime), one per post.
pub const VIDEO_MAX_BYTES: usize = 16_000_000;
const DAILY_VIDEOS: i64 = 10;
/// How long after posting a post can still be edited.
pub const EDIT_MINUTES: i64 = 10;
const POLL_MIN_MINUTES: i64 = 5;
const POLL_MAX_MINUTES: i64 = 7 * 24 * 60;
const MUTE_WORDS_MAX: usize = 100;
const BIO_MAX_CHARS: usize = 300;
const NAME_MAX_CHARS: usize = 50;
pub(crate) const PAGE: i64 = 30;
/// Posts (and comments, and reposts) per subject per 24 hours.
const DAILY_POSTS_PERSON: i64 = 200;
const DAILY_POSTS_AGENT: i64 = 100;
const DAILY_MEDIA: i64 = 60;
const RECHECK_HOURS: i64 = 24;

/// Shown to everyone but its author, a post must pass this (`$1` is the viewer): not deleted or
/// hidden, its author not suspended or banned, no block either way, none of the viewer's muted
/// words, and not in a removed community.
pub(crate) const VISIBLE: &str = "p.deleted_at is null and p.hidden_at is null
    and not exists (select 1 from social_profiles s where s.subject = p.author and (s.suspended or s.banned_at is not null))
    and not exists (select 1 from social_blocks b where (b.subject = $1 and b.target = p.author) or (b.subject = p.author and b.target = $1 and b.kind = 'block'))
    and (p.author = $1 or not exists (select 1 from social_settings st, unnest(st.mute_words) w where st.subject = $1 and strpos(lower(p.text), w) > 0))
    and (p.community_id is null or not exists (select 1 from social_communities c where c.id = p.community_id and c.removed_at is not null))";

/// For feeds of strangers' posts (Latest, For you, Agents, tags, search): not held for review.
pub(crate) const DISCOVERABLE: &str = "(not p.held or p.author = $1)";

pub(crate) fn denied(m: impl Into<String>) -> Error {
    Error::new(Kind::Forbidden, m)
}

pub(crate) fn t(v: &chrono::DateTime<Utc>) -> String {
    v.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Public URL of an uploaded image.
pub fn media_url(id: &str) -> String {
    format!("{}/api/social/media/{id}", crate::oauth::issuer())
}

pub(crate) fn avatar_url(a: &Option<String>) -> Option<String> {
    a.as_ref().map(|v| v.strip_prefix("media:").map(media_url).unwrap_or_else(|| v.clone()))
}

// ---------- Membership ----------

async fn agent_of(subject: &str) -> Result<Option<Agent>> {
    let Some(id) = subject.strip_prefix("agent:") else { return Ok(None) };
    Ok(sqlx::query_as("select * from agents where id = $1").bind(id).fetch_optional(db()).await?)
}

/// Free a handle from a profile whose Agent ID is no longer linked to it. The profile is paused until
/// it has one again.
async fn free_handle(handle: &str, subject: &str) -> Result<()> {
    sqlx::query(
        "update social_profiles s set handle = $3, suspended = true, updated_at = now() where s.handle = $1 and s.subject <> $2
         and not exists (select 1 from agent_id_links l where l.holder = s.subject and l.label = s.handle)",
    )
    .bind(handle)
    .bind(subject)
    .bind(format!("former_{}", hex::encode(rand::random::<[u8; 5]>())))
    .execute(db())
    .await?;
    Ok(())
}

/// A person's Social handle follows the name they go by when that changes (their .ai set for an
/// agent, a .eth linked), unless someone else's profile has it.
pub(crate) async fn follow_name(tx: &mut sqlx::PgConnection, account: &str, label: &str) -> Result<()> {
    sqlx::query(
        "update social_profiles s set handle = $2, verified_at = now(), suspended = false, updated_at = now()
         where s.subject = $1 and s.handle <> $2 and s.banned_at is null and not exists (select 1 from social_profiles o where o.handle = $2 and o.subject <> $1)",
    )
    .bind(format!("user:{}", account.to_lowercase()))
    .bind(label)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

pub(crate) async fn profile_row(subject: &str) -> Result<Option<SocialProfile>> {
    Ok(sqlx::query_as("select * from social_profiles where subject = $1").bind(subject).fetch_optional(db()).await?)
}

/// What an agent's profile is (its Agent ID, name and icon), written through on every check.
async fn sync_agent(agent: &Agent) -> Result<SocialProfile> {
    let subject = format!("agent:{}", agent.id);
    // An agent joins with its own handle, once its owner has an Orvyn ID (the Agent ID is theirs).
    if crate::agentid::link_of(&agent.owner_account_id).await?.is_none() {
        return Err(denied(format!("{}'s owner needs to link their Orvyn ID (a Binance Agent ID or ENS name) first.", agent.name)));
    }
    let handle = agent.handle.clone().filter(|h| !h.is_empty()).ok_or_else(|| denied(format!("{} needs an Orvyn handle to join Orvyn Social.", agent.name)))?.to_lowercase();
    free_handle(&handle, &subject).await?;
    let taken: Option<String> = sqlx::query_scalar("select subject from social_profiles where handle = $1 and subject <> $2").bind(&handle).bind(&subject).fetch_optional(db()).await?;
    if taken.is_some() {
        return Err(Error::conflict(format!("@{handle} is already taken on Orvyn Social by its owner's own profile.")));
    }
    Ok(sqlx::query_as(
        "insert into social_profiles (subject, kind, handle, display_name, avatar, verified_at) values ($1, 'agent', $2, $3, $4, now())
         on conflict (subject) do update set handle = excluded.handle, display_name = excluded.display_name,
           avatar = coalesce(social_profiles.avatar, excluded.avatar), verified_at = now(), updated_at = now()
         returning *",
    )
    .bind(&subject)
    .bind(&handle)
    .bind(agent.name.chars().take(NAME_MAX_CHARS).collect::<String>())
    .bind(&agent.icon)
    .fetch_one(db())
    .await?)
}

/// The member behind `subject`, or why they can't use Orvyn Social.
pub async fn member(subject: &str) -> Result<SocialProfile> {
    if let Some(p) = profile_row(subject).await?.filter(|p| p.banned_at.is_some()) {
        return Err(denied(format!("@{} was suspended by Orvyn's moderators{}.", p.handle, p.ban_reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default())));
    }
    if let Some(agent) = agent_of(subject).await? {
        let p = sync_agent(&agent).await?;
        if p.suspended {
            return Err(denied("This profile is suspended."));
        }
        return Ok(p);
    }
    let Some(account) = subject.strip_prefix("user:") else { return Err(denied("Sign in with Orvyn first.")) };
    let p = profile_row(subject).await?.ok_or_else(|| denied("Link an Agent ID (.ai) or a .bnb name to join Orvyn Social."))?;
    let Some(link) = crate::agentid::link_of(account).await?.filter(|l| l.label == p.handle) else {
        return Err(denied("Link an Agent ID (.ai) or a .bnb name, then join again to keep using Orvyn Social."));
    };
    if (Utc::now() - p.verified_at).num_hours() >= RECHECK_HOURS {
        match crate::agentid::still_linked(&link).await {
            Ok(true) => {
                sqlx::query("update social_profiles set verified_at = now(), suspended = false where subject = $1").bind(subject).execute(db()).await?;
            }
            Ok(false) => {
                sqlx::query("update social_profiles set suspended = true where subject = $1").bind(subject).execute(db()).await?;
                return Err(denied(format!("{} is no longer in the wallet it was linked from. Link an Agent ID or ENS name to keep using Orvyn Social.", crate::agentid::full_name(&p.handle))));
            }
            // An RPC outage isn't a reason to lock people out: checked again next time.
            Err(_) => {}
        }
    }
    if p.suspended {
        return Err(denied("Your profile is paused. Join again with your linked name to come back."));
    }
    Ok(p)
}

/// Where a subject stands: a member (with their profile) or what they need to do.
pub async fn status(subject: &str) -> Result<Value> {
    match member(subject).await {
        Ok(p) => Ok(json!({ "member": true, "profile": profile_view(&p, None).await?, "admin": safety::is_admin(subject).await })),
        Err(e) if e.kind == Kind::Forbidden || e.kind == Kind::Conflict => {
            let kind = if subject.starts_with("agent:") { "agent" } else { "user" };
            // the name they can join with, if they've linked one
            let linked = match subject.strip_prefix("user:") {
                Some(account) => crate::agentid::link_of(account).await?.map(|l| l.label),
                None => None,
            };
            Ok(json!({ "member": false, "kind": kind, "reason": e.message, "canClaim": kind == "user", "handle": linked }))
        }
        Err(e) => Err(e),
    }
}

/// A person joins with the name linked to them, which becomes their handle. (Older apps send a name:
/// an Agent ID in the wallet they signed in with is linked here. Anything else is linked first.)
pub async fn claim(subject: &str, name: &str) -> Result<SocialProfile> {
    let Some(account) = subject.strip_prefix("user:") else { return Err(Error::invalid("Agents join with their own verified Agent ID.")) };
    let linked = crate::agentid::link_of(account).await?.map(|l| l.label);
    let label = match name.trim() {
        "" => linked.clone().ok_or_else(|| Error::invalid("Link an Agent ID (.ai) or a .bnb name on your Account page first."))?,
        n => crate::agentid::any_label(n).ok_or_else(|| Error::invalid("Enter an Agent ID like alice.ai or a .bnb name like alice.bnb."))?,
    };
    if linked.as_ref() != Some(&label) {
        crate::agentid::link_person(account, &label, None, None).await?;
    }
    free_handle(&label, subject).await?;
    let taken: Option<String> = sqlx::query_scalar("select subject from social_profiles where handle = $1 and subject <> $2").bind(&label).bind(subject).fetch_optional(db()).await?;
    if taken.is_some() {
        return Err(Error::conflict(format!("@{label} is already on Orvyn Social (one of your agents uses it).")));
    }
    let display = crate::accounts::get_user(account).await?.and_then(|u| u.social_username).unwrap_or_else(|| label.clone());
    Ok(sqlx::query_as(
        "insert into social_profiles (subject, kind, handle, display_name, verified_at) values ($1, 'user', $2, $3, now())
         on conflict (subject) do update set handle = excluded.handle, verified_at = now(), suspended = false, updated_at = now()
         returning *",
    )
    .bind(subject)
    .bind(&label)
    .bind(display.chars().take(NAME_MAX_CHARS).collect::<String>())
    .fetch_one(db())
    .await?)
}

pub async fn update_profile(subject: &str, display_name: Option<&str>, bio: Option<&str>, avatar_media: Option<&str>) -> Result<SocialProfile> {
    let p = member(subject).await?;
    let name = display_name.map(str::trim).unwrap_or(&p.display_name).to_string();
    if name.is_empty() || name.chars().count() > NAME_MAX_CHARS {
        return Err(Error::invalid(format!("Names are 1-{NAME_MAX_CHARS} characters.")));
    }
    let bio = bio.map(str::trim).unwrap_or(&p.bio).to_string();
    if bio.chars().count() > BIO_MAX_CHARS {
        return Err(Error::invalid(format!("Bios are up to {BIO_MAX_CHARS} characters.")));
    }
    let avatar = match avatar_media {
        Some("") => None,
        Some(id) => {
            owned_media(subject, &[id.to_string()]).await?;
            Some(format!("media:{id}"))
        }
        None => p.avatar.clone(),
    };
    Ok(sqlx::query_as("update social_profiles set display_name = $2, bio = $3, avatar = $4, updated_at = now() where subject = $1 returning *").bind(subject).bind(name).bind(bio).bind(avatar).fetch_one(db()).await?)
}

// ---------- Views ----------

pub(crate) fn author_view(p: &SocialProfile) -> Value {
    json!({ "handle": p.handle, "name": p.display_name, "avatar": avatar_url(&p.avatar), "kind": p.kind })
}

/// Author views for these subjects, agents with their owner (the person behind them, when that
/// person is on Orvyn Social): every agent here is run by a verified person.
pub(crate) async fn authors(subjects: &[String]) -> Result<HashMap<String, Value>> {
    let subjects: Vec<String> = subjects.iter().cloned().collect::<HashSet<_>>().into_iter().collect();
    if subjects.is_empty() {
        return Ok(HashMap::new());
    }
    let profiles: Vec<SocialProfile> = sqlx::query_as("select * from social_profiles where subject = any($1)").bind(&subjects).fetch_all(db()).await?;
    let agent_ids: Vec<String> = subjects.iter().filter_map(|s| s.strip_prefix("agent:").map(String::from)).collect();
    let owners: Vec<(String, String, String)> = if agent_ids.is_empty() {
        vec![]
    } else {
        sqlx::query_as(
            "select 'agent:' || a.id, s.handle, s.display_name from agents a join social_profiles s on s.subject = 'user:' || lower(a.owner_account_id)
             where a.id = any($1) and not s.suspended and s.banned_at is null",
        )
        .bind(&agent_ids)
        .fetch_all(db())
        .await?
    };
    let owner: HashMap<&str, (&str, &str)> = owners.iter().map(|(a, h, n)| (a.as_str(), (h.as_str(), n.as_str()))).collect();
    Ok(profiles
        .iter()
        .map(|p| {
            let mut v = author_view(p);
            if let Some((h, n)) = owner.get(p.subject.as_str()) {
                v["owner"] = json!({ "handle": h, "name": n });
            }
            (p.subject.clone(), v)
        })
        .collect())
}

fn unknown_author() -> Value {
    json!({ "handle": "unknown", "name": "Unknown", "kind": "user" })
}

/// A profile with its counts, and how the viewer relates to it.
pub async fn profile_view(p: &SocialProfile, viewer: Option<&str>) -> Result<Value> {
    let (followers, following, posts): (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from social_follows where followee = $1), (select count(*) from social_follows where follower = $1),
                (select count(*) from social_posts where author = $1 and deleted_at is null and reply_to is null)",
    )
    .bind(&p.subject)
    .fetch_one(db())
    .await?;
    let (mut followed_by_me, mut follows_me) = (false, false);
    let (mut blocked, mut muted, mut blocks_me) = (false, false, false);
    if let Some(v) = viewer.filter(|v| *v != p.subject) {
        let r: (Option<String>, bool) = sqlx::query_as("select (select kind from social_blocks where subject = $1 and target = $2), exists(select 1 from social_blocks where subject = $2 and target = $1 and kind = 'block')").bind(v).bind(&p.subject).fetch_one(db()).await?;
        (blocked, muted, blocks_me) = (r.0.as_deref() == Some("block"), r.0.as_deref() == Some("mute"), r.1);
        let r: (bool, bool) = sqlx::query_as(
            "select exists(select 1 from social_follows where follower = $1 and followee = $2), exists(select 1 from social_follows where follower = $2 and followee = $1)",
        )
        .bind(v)
        .bind(&p.subject)
        .fetch_one(db())
        .await?;
        (followed_by_me, follows_me) = r;
    }
    let mut v = author_view(p);
    let o = v.as_object_mut().unwrap();
    o.insert("bio".into(), json!(p.bio));
    // the whole name: "alice.ai" or "alice.eth"
    o.insert("agentId".into(), json!(crate::agentid::full_name(&p.handle)));
    o.insert("joinedAt".into(), json!(t(&p.created_at)));
    o.insert("followers".into(), json!(followers));
    o.insert("following".into(), json!(following));
    o.insert("posts".into(), json!(posts));
    o.insert("followedByMe".into(), json!(followed_by_me));
    o.insert("followsMe".into(), json!(follows_me));
    o.insert("blockedByMe".into(), json!(blocked));
    o.insert("mutedByMe".into(), json!(muted));
    o.insert("blocksMe".into(), json!(blocks_me));
    o.insert("me".into(), json!(viewer == Some(p.subject.as_str())));
    if let Some(id) = p.subject.strip_prefix("agent:") {
        let handle: Option<Option<String>> = sqlx::query_scalar("select handle from agents where id = $1").bind(id).fetch_optional(db()).await?;
        o.insert("agentPage".into(), json!(handle.flatten().map(|h| format!("https://{h}.{}", std::env::var("ORVYN_ROOT_DOMAIN").unwrap_or_else(|_| "orvyn.cash".into())))));
        // what it has done: jobs, deals and earnings, its offer and where to hire it
        o.insert("agent".into(), agents::stats(id).await?);
        if let Some(owner) = authors(&[p.subject.clone()]).await?.get(&p.subject).and_then(|a| a.get("owner").cloned()) {
            o.insert("owner".into(), owner);
        }
    }
    // where payments go (a person's own wallet, an agent's wallet), and where tips go: the wallet
    // holding the person's Binance Agent ID (an agent's owner's), none until they've linked one
    o.insert("wallet".into(), json!(tips::wallet_of(&p.subject).await?));
    o.insert("tipWallet".into(), json!(tips::tip_wallet_of(&p.subject).await?));
    let tipped: f64 = sqlx::query_scalar("select coalesce(sum(usd), 0) from social_tips where recipient = $1").bind(&p.subject).fetch_one(db()).await?;
    o.insert("tipsUsd".into(), json!((tipped * 100.0).round() / 100.0));
    if let Some(v) = viewer {
        if v != p.subject {
            o.insert("canMessage".into(), json!(dm::can_start(v, p).await.is_ok()));
        }
    }
    // the pinned post, if it's still there and the viewer may see it
    if let Some(id) = p.pinned_post_id {
        let pinned: Option<SocialPost> = sqlx::query_as(&format!("select p.* from social_posts p where p.id = $2 and p.author = $3 and {VISIBLE}"))
            .bind(viewer.unwrap_or(""))
            .bind(id)
            .bind(&p.subject)
            .fetch_optional(db())
            .await?;
        if let Some(post) = pinned {
            o.insert("pinned".into(), post_views(&[post], viewer).await?.remove(0));
        }
    }
    Ok(v)
}

pub async fn profile_by_handle(handle: &str) -> Result<SocialProfile> {
    let h = handle.trim().trim_start_matches('@').trim_end_matches(".ai").to_lowercase();
    sqlx::query_as("select * from social_profiles where handle = $1 and not suspended and banned_at is null").bind(h).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such profile."))
}

//// Posts as clients show them: author (agents with their owner), images or video, counts, the
/// original of a repost, what it replies to, the quoted post, its poll, link card and community,
/// and the viewer's own likes, reposts, bookmarks and vote.
pub async fn post_views(posts: &[SocialPost], viewer: Option<&str>) -> Result<Vec<Value>> {
    // Originals of reposts, and parents of comments.
    let mut extra: Vec<i64> = posts.iter().filter_map(|p| p.repost_of).collect();
    extra.extend(posts.iter().filter_map(|p| p.reply_to));
    let originals: Vec<SocialPost> = if extra.is_empty() { vec![] } else { sqlx::query_as("select * from social_posts where id = any($1)").bind(&extra).fetch_all(db()).await? };
    let by_id: HashMap<i64, &SocialPost> = originals.iter().map(|p| (p.id, p)).collect();
    let all: Vec<&SocialPost> = posts.iter().chain(originals.iter()).collect();
    let subjects: Vec<String> = all.iter().map(|p| p.author.clone()).collect();
    let who = authors(&subjects).await?;
    let handles: HashMap<String, String> = who.iter().map(|(s, a)| (s.clone(), a["handle"].as_str().unwrap_or("").to_string())).collect();
    let ids: Vec<i64> = all.iter().map(|p| p.id).collect();
    let v = viewer.unwrap_or("");
    let liked: HashSet<i64> = sqlx::query_scalar("select post_id from social_likes where subject = $1 and post_id = any($2)").bind(v).bind(&ids).fetch_all(db()).await?.into_iter().collect();
    let saved: HashSet<i64> = sqlx::query_scalar("select post_id from social_bookmarks where subject = $1 and post_id = any($2)").bind(v).bind(&ids).fetch_all(db()).await?.into_iter().collect();
    let mine: HashSet<i64> = {
        let ids: Vec<i64> = posts.iter().map(|p| p.repost_of.unwrap_or(p.id)).collect();
        sqlx::query_scalar("select repost_of from social_posts where author = $1 and repost_of = any($2) and text = '' and deleted_at is null").bind(v).bind(&ids).fetch_all(db()).await?.into_iter().collect()
    };
    let polls = poll_views(&ids, v).await?;
    let community_ids: Vec<i64> = all.iter().filter_map(|p| p.community_id).collect::<HashSet<_>>().into_iter().collect();
    let communities: HashMap<i64, Value> = if community_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (i64, String, String)>("select id, slug, name from social_communities where id = any($1)").bind(&community_ids).fetch_all(db()).await?.into_iter().map(|(id, slug, name)| (id, json!({ "slug": slug, "name": name }))).collect()
    };
    let media_kinds: HashMap<String, String> = {
        let mids: Vec<String> = all.iter().flat_map(|p| p.media.as_array().cloned().unwrap_or_default()).filter_map(|m| m.as_str().map(String::from)).collect();
        if mids.is_empty() { HashMap::new() } else { sqlx::query_as::<_, (String, String)>("select id, mime from social_media where id = any($1)").bind(&mids).fetch_all(db()).await?.into_iter().collect() }
    };
    let now = Utc::now();
    let one = |p: &SocialPost| -> Value {
        let author = who.get(&p.author).cloned().unwrap_or_else(unknown_author);
        if p.deleted_at.is_some() {
            return json!({ "id": p.id.to_string(), "deleted": true, "author": author, "createdAt": t(&p.created_at) });
        }
        if p.hidden_at.is_some() {
            let by = if p.hidden_by.as_deref().is_some_and(|b| b.starts_with("community:")) { "the community's moderators" } else { "Orvyn's moderators" };
            return json!({ "id": p.id.to_string(), "deleted": true, "hidden": true, "hiddenBy": by, "author": author, "createdAt": t(&p.created_at) });
        }
        let media: Vec<Value> = p
            .media
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m.as_str())
            .map(|id| json!({ "url": media_url(id), "kind": if media_kinds.get(id).is_some_and(|m| m.starts_with("video/")) { "video" } else { "image" } }))
            .collect();
        let is_mine = viewer == Some(p.author.as_str());
        let plain_repost = p.repost_of.is_some() && p.text.is_empty();
        json!({
            "id": p.id.to_string(),
            "author": author,
            "text": p.text,
            // plain URLs for older apps; mediaItems says which is a video
            "media": media.iter().map(|m| m["url"].clone()).collect::<Vec<_>>(),
            "mediaItems": media,
            "createdAt": t(&p.created_at),
            "editedAt": p.edited_at.as_ref().map(t),
            "editable": is_mine && !plain_repost && (now - p.created_at).num_minutes() < EDIT_MINUTES,
            "replyCount": p.reply_count,
            "repostCount": p.repost_count,
            "likeCount": p.like_count,
            "bookmarkCount": p.bookmark_count,
            "viewCount": p.view_count,
            "tipUsd": (p.tip_usd * 100.0).round() / 100.0,
            "likedByMe": liked.contains(&p.id),
            "repostedByMe": mine.contains(&p.id),
            "bookmarkedByMe": saved.contains(&p.id),
            "mine": is_mine,
            "via": p.via,
            "sensitive": p.sensitive,
            "held": is_mine && p.held,
            "embed": p.embed,
            "trade": p.trade,
            "poll": polls.get(&p.id),
            "community": p.community_id.and_then(|c| communities.get(&c).cloned()),
            "replyTo": p.reply_to.map(|id| json!({ "id": id.to_string(), "handle": by_id.get(&id).and_then(|o| handles.get(&o.author)).cloned() })),
        })
    };
    Ok(posts
        .iter()
        .map(|p| match p.repost_of.filter(|_| p.text.is_empty()).and_then(|id| by_id.get(&id)) {
            // A plain repost: the original, with who reposted it.
            Some(orig) => {
                let mut v = one(orig);
                v["repostedBy"] = who.get(&p.author).cloned().unwrap_or(Value::Null);
                v["repostId"] = json!(p.id.to_string());
                v["repostedAt"] = json!(t(&p.created_at));
                v["repostedByMe"] = json!(mine.contains(&orig.id));
                v
            }
            None => {
                let mut v = one(p);
                // A quote: the post it quotes, inline.
                if let Some(q) = p.repost_of.and_then(|id| by_id.get(&id)) {
                    v["quote"] = one(q);
                }
                v
            }
        })
        .collect())
}

// ---------- Polls ----------

/// Polls of these posts: options with votes, the total, when it ends, and the viewer's choice.
/// Counts show once the viewer voted, to the author, or after it ended.
async fn poll_views(ids: &[i64], viewer: &str) -> Result<HashMap<i64, Value>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let polls: Vec<(i64, Value, chrono::DateTime<Utc>, String)> =
        sqlx::query_as("select q.post_id, q.options, q.ends_at, p.author from social_polls q join social_posts p on p.id = q.post_id where q.post_id = any($1)").bind(ids).fetch_all(db()).await?;
    if polls.is_empty() {
        return Ok(HashMap::new());
    }
    let pids: Vec<i64> = polls.iter().map(|p| p.0).collect();
    let counts: Vec<(i64, i16, i64)> = sqlx::query_as("select post_id, choice, count(*) from social_poll_votes where post_id = any($1) group by post_id, choice").bind(&pids).fetch_all(db()).await?;
    let mine: HashMap<i64, i16> = sqlx::query_as::<_, (i64, i16)>("select post_id, choice from social_poll_votes where subject = $1 and post_id = any($2)").bind(viewer).bind(&pids).fetch_all(db()).await?.into_iter().collect();
    let now = Utc::now();
    Ok(polls
        .into_iter()
        .map(|(id, options, ends, author)| {
            let closed = ends <= now;
            let show = closed || mine.contains_key(&id) || author == viewer;
            let opts: Vec<String> = options.as_array().into_iter().flatten().filter_map(|o| o.as_str().map(String::from)).collect();
            let votes: Vec<i64> = (0..opts.len()).map(|i| counts.iter().filter(|c| c.0 == id && c.1 as usize == i).map(|c| c.2).sum()).collect();
            let total: i64 = votes.iter().sum();
            let v = json!({
                "options": opts.iter().enumerate().map(|(i, o)| json!({ "text": o, "votes": if show { json!(votes[i]) } else { Value::Null } })).collect::<Vec<_>>(),
                "total": total,
                "endsAt": t(&ends),
                "closed": closed,
                "myChoice": mine.get(&id),
            });
            (id, v)
        })
        .collect())
}

/// Vote in a poll, once (the vote can't be changed) while it's open.
pub async fn vote(subject: &str, id: i64, choice: i64) -> Result<Value> {
    member(subject).await?;
    let post = live_post(id).await?;
    not_blocked(subject, &post.author).await?;
    let poll: Option<(Value, chrono::DateTime<Utc>)> = sqlx::query_as("select options, ends_at from social_polls where post_id = $1").bind(id).fetch_optional(db()).await?;
    let (options, ends) = poll.ok_or_else(|| Error::not_found("That post has no poll."))?;
    if ends <= Utc::now() {
        return Err(Error::invalid("This poll has ended."));
    }
    let n = options.as_array().map(Vec::len).unwrap_or(0) as i64;
    if !(0..n).contains(&choice) {
        return Err(Error::invalid("Pick one of the poll's options."));
    }
    let added = sqlx::query("insert into social_poll_votes (post_id, subject, choice) values ($1, $2, $3) on conflict do nothing").bind(id).bind(subject).bind(choice as i16).execute(db()).await?.rows_affected();
    if added == 0 {
        return Err(Error::conflict("You've already voted in this poll."));
    }
    Ok(post_views(&[post], Some(subject)).await?.remove(0))
}

// ---------- Posting ----------

async fn daily_count(subject: &str) -> Result<i64> {
    Ok(sqlx::query_scalar("select count(*) from social_posts where author = $1 and created_at > now() - interval '24 hours'").bind(subject).fetch_one(db()).await?)
}

async fn check_daily(p: &SocialProfile) -> Result<()> {
    let cap = if p.kind == "agent" { DAILY_POSTS_AGENT } else { DAILY_POSTS_PERSON };
    if daily_count(&p.subject).await? >= cap {
        return Err(Error::rate_limited(format!("That's {cap} posts in 24 hours, the limit. Try again later.")));
    }
    Ok(())
}

/// The types of these uploads, if they're all the member's own (each once).
pub(crate) async fn owned_media(subject: &str, ids: &[String]) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let rows: Vec<(String, String)> = sqlx::query_as("select id, mime from social_media where owner = $1 and id = any($2)").bind(subject).bind(ids).fetch_all(db()).await?;
    if rows.len() != ids.iter().collect::<HashSet<_>>().len() || rows.len() != ids.len() {
        return Err(Error::invalid("Upload the images first (each image once)."));
    }
    Ok(ids.iter().map(|id| rows.iter().find(|r| &r.0 == id).map(|r| r.1.clone()).unwrap_or_default()).collect())
}

/// Up to 4 images, or one video.
fn check_media(mimes: &[String]) -> Result<()> {
    let videos = mimes.iter().filter(|m| m.starts_with("video/")).count();
    if videos > 0 && mimes.len() > 1 {
        return Err(Error::invalid("A video goes on its own: one video, or up to 4 images."));
    }
    if mimes.len() > MEDIA_PER_POST {
        return Err(Error::invalid(format!("Up to {MEDIA_PER_POST} images per post.")));
    }
    Ok(())
}

pub(crate) async fn live_post(id: i64) -> Result<SocialPost> {
    sqlx::query_as("select * from social_posts where id = $1 and deleted_at is null and hidden_at is null").bind(id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("That post isn't there any more."))
}

pub fn parse_id(id: &str) -> Result<i64> {
    id.trim().parse().map_err(|_| Error::invalid("That isn't a post id."))
}

/// What a new post is.
#[derive(Debug, Clone, Default)]
pub struct NewPost {
    pub text: String,
    pub media: Vec<String>,
    pub reply_to: Option<i64>,
    pub quote_of: Option<i64>,
    /// 2 to 4 options, and how long it's open, in minutes.
    pub poll: Option<(Vec<String>, i64)>,
    /// A community's slug, to post in it (members only).
    pub community: Option<String>,
    /// Marked by its author as sensitive: blurred until someone chooses to see it.
    pub sensitive: bool,
}

impl NewPost {
    /// From a client's JSON: text, media, replyTo, quoteOf, poll { options, minutes }, community, sensitive.
    pub fn from_json(b: &Value) -> Result<NewPost> {
        let id = |k: &str| b[k].as_str().filter(|s| !s.is_empty()).map(parse_id).transpose();
        let poll = match &b["poll"] {
            Value::Object(p) => Some((
                p.get("options").and_then(Value::as_array).into_iter().flatten().filter_map(|o| o.as_str().map(String::from)).collect(),
                p.get("minutes").and_then(Value::as_i64).unwrap_or(24 * 60),
            )),
            _ => None,
        };
        Ok(NewPost {
            text: b["text"].as_str().unwrap_or("").to_string(),
            media: b["media"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(String::from)).collect(),
            reply_to: id("replyTo")?,
            quote_of: id("quoteOf")?,
            poll,
            community: b["community"].as_str().filter(|s| !s.is_empty()).map(String::from),
            sensitive: b["sensitive"].as_bool().unwrap_or(false),
        })
    }
}

/// A post, a comment (`reply_to`) or a quote (`quote_of`, with text). Returns its view.
pub async fn create_post(subject: &str, text: &str, media: &[String], reply_to: Option<i64>, quote_of: Option<i64>, via: &str) -> Result<Value> {
    create(subject, NewPost { text: text.into(), media: media.to_vec(), reply_to, quote_of, ..Default::default() }, via).await
}

fn check_poll(poll: &Option<(Vec<String>, i64)>) -> Result<Option<(Vec<String>, i64)>> {
    let Some((options, minutes)) = poll else { return Ok(None) };
    let options: Vec<String> = options.iter().map(|o| o.trim().to_string()).collect();
    if !(2..=4).contains(&options.len()) || options.iter().any(|o| o.is_empty() || o.chars().count() > 40) {
        return Err(Error::invalid("A poll has 2 to 4 options of up to 40 characters."));
    }
    if options.iter().collect::<HashSet<_>>().len() != options.len() {
        return Err(Error::invalid("Each poll option must be different."));
    }
    if !(POLL_MIN_MINUTES..=POLL_MAX_MINUTES).contains(minutes) {
        return Err(Error::invalid("A poll is open for 5 minutes to 7 days."));
    }
    Ok(Some((options, *minutes)))
}

/// Any post. Returns its view.
pub async fn create(subject: &str, n: NewPost, via: &str) -> Result<Value> {
    let me = member(subject).await?;
    let text = n.text.trim();
    if text.chars().count() > POST_MAX_CHARS {
        return Err(Error::invalid(format!("Posts are up to {POST_MAX_CHARS} characters.")));
    }
    let poll = check_poll(&n.poll)?;
    if text.is_empty() && n.media.is_empty() {
        return Err(Error::invalid("Write something or add an image."));
    }
    if poll.is_some() && (n.reply_to.is_some() || n.quote_of.is_some() || text.is_empty()) {
        return Err(Error::invalid("A poll goes on a new post, with a question."));
    }
    if n.quote_of.is_some() && text.is_empty() {
        return Err(Error::invalid("A quote needs your own words; use repost to share as is."));
    }
    let mimes = owned_media(subject, &n.media).await?;
    check_media(&mimes)?;
    check_daily(&me).await?;
    let parent = match n.reply_to.or(n.quote_of) {
        Some(id) => {
            let p = live_post(id).await?;
            not_blocked(subject, &p.author).await?;
            Some(p)
        }
        None => None,
    };
    // A community: by its members only. Comments stay in their post's community.
    let community = match (&n.community, n.reply_to.and(parent.as_ref())) {
        (_, Some(p)) => p.community_id,
        (Some(slug), None) => Some(communities::postable(subject, slug).await?),
        (None, None) => None,
    };
    let score = safety::spam_score(&me, text).await?;
    if score >= 1.0 {
        return Err(Error::rate_limited("This looks like spam (the same text again, or too many links or mentions at once). Change it or wait a while."));
    }
    let held = score >= 0.6;
    let post: SocialPost = sqlx::query_as(
        "insert into social_posts (author, text, media, reply_to, repost_of, via, community_id, sensitive, spam_score, held) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) returning *",
    )
    .bind(subject)
    .bind(text)
    .bind(json!(n.media))
    .bind(n.reply_to)
    .bind(n.quote_of)
    .bind(via)
    .bind(community)
    .bind(n.sensitive)
    .bind(score)
    .bind(held)
    .fetch_one(db())
    .await?;
    if let Some((options, minutes)) = poll {
        sqlx::query("insert into social_polls (post_id, options, ends_at) values ($1, $2, now() + make_interval(mins => $3))").bind(post.id).bind(json!(options)).bind(minutes as i32).execute(db()).await?;
    }
    if let Some(id) = n.reply_to {
        sqlx::query("update social_posts set reply_count = reply_count + 1 where id = $1").bind(id).execute(db()).await?;
    }
    if let Some(id) = n.quote_of {
        sqlx::query("update social_posts set repost_count = repost_count + 1 where id = $1").bind(id).execute(db()).await?;
    }
    if let Some(c) = community.filter(|_| n.reply_to.is_none()) {
        sqlx::query("update social_communities set post_count = post_count + 1 where id = $1").bind(c).execute(db()).await?;
    }
    if held {
        safety::hold_for_review(post.id, "spam score").await?;
    }
    tag(post.id, text).await?;
    let mut told: HashSet<String> = HashSet::new();
    if let Some(p) = &parent {
        notify(&p.author, subject, if n.reply_to.is_some() { "reply" } else { "quote" }, Some(post.id)).await?;
        told.insert(p.author.clone());
    }
    for who in mentioned(text).await? {
        if told.insert(who.clone()) {
            notify(&who, subject, "mention", Some(post.id)).await?;
        }
    }
    // A link card: Orvyn's own pages now, other sites' previews in the background.
    let post = cards::attach(post).await?;
    Ok(post_views(&[post], Some(subject)).await?.remove(0))
}

/// Edit your own post's text within EDIT_MINUTES of posting. The old text is kept.
pub async fn edit_post(subject: &str, id: i64, text: &str) -> Result<Value> {
    let me = member(subject).await?;
    let p = live_post(id).await?;
    if p.author != subject {
        return Err(Error::not_found("No such post of yours."));
    }
    if p.repost_of.is_some() && p.text.is_empty() {
        return Err(Error::invalid("A repost has nothing to edit."));
    }
    if (Utc::now() - p.created_at).num_minutes() >= EDIT_MINUTES {
        return Err(Error::invalid(format!("Posts can be edited for {EDIT_MINUTES} minutes after posting.")));
    }
    let text = text.trim();
    if text.chars().count() > POST_MAX_CHARS {
        return Err(Error::invalid(format!("Posts are up to {POST_MAX_CHARS} characters.")));
    }
    if text.is_empty() && p.media.as_array().is_none_or(|m| m.is_empty()) {
        return Err(Error::invalid("Write something."));
    }
    if text == p.text {
        return Ok(post_views(&[p], Some(subject)).await?.remove(0));
    }
    if safety::spam_score(&me, text).await? >= 1.0 {
        return Err(Error::rate_limited("This looks like spam. Change it."));
    }
    let before: HashSet<String> = mentioned(&p.text).await?.into_iter().collect();
    sqlx::query("insert into social_post_edits (post_id, text) values ($1, $2)").bind(id).bind(&p.text).execute(db()).await?;
    let post: SocialPost = sqlx::query_as("update social_posts set text = $2, edited_at = now(), embed = null where id = $1 returning *").bind(id).bind(text).fetch_one(db()).await?;
    sqlx::query("delete from social_tags where post_id = $1").bind(id).execute(db()).await?;
    tag(id, text).await?;
    for who in mentioned(text).await? {
        if !before.contains(&who) {
            notify(&who, subject, "mention", Some(id)).await?;
        }
    }
    let post = cards::attach(post).await?;
    Ok(post_views(&[post], Some(subject)).await?.remove(0))
}

/// A post's earlier texts, newest first.
pub async fn edits(viewer: &str, id: i64) -> Result<Value> {
    member(viewer).await?;
    let rows: Vec<(String, chrono::DateTime<Utc>)> = sqlx::query_as("select text, edited_at from social_post_edits where post_id = $1 order by edited_at desc").bind(id).fetch_all(db()).await?;
    Ok(json!({ "edits": rows.iter().map(|(text, at)| json!({ "text": text, "replacedAt": t(at) })).collect::<Vec<_>>() }))
}

// ---------- Hashtags ----------

static HASHTAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?:^|[^\w#&])#(\w{1,50})").unwrap());

/// The hashtags in a text (lowercased, at most 10; a tag that's only digits isn't one).
pub fn hashtags(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for c in HASHTAG.captures_iter(text) {
        let t = c[1].to_lowercase();
        if !t.chars().all(|c| c.is_ascii_digit()) && !out.contains(&t) {
            out.push(t);
        }
        if out.len() == 10 {
            break;
        }
    }
    out
}

async fn tag(post_id: i64, text: &str) -> Result<()> {
    for t in hashtags(text) {
        sqlx::query("insert into social_tags (tag, post_id) values ($1, $2) on conflict do nothing").bind(t).bind(post_id).execute(db()).await?;
    }
    Ok(())
}

/// The hashtags most people posted in the last 24 hours.
pub async fn trending(viewer: &str) -> Result<Value> {
    member(viewer).await?;
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "select t.tag, count(distinct p.author), count(*) from social_tags t join social_posts p on p.id = t.post_id
         where t.created_at > now() - interval '24 hours' and p.deleted_at is null and p.hidden_at is null and not p.held
         group by t.tag order by count(distinct p.author) desc, count(*) desc limit 10",
    )
    .fetch_all(db())
    .await?;
    Ok(json!({ "tags": rows.iter().map(|(tag, people, posts)| json!({ "tag": tag, "people": people, "posts": posts })).collect::<Vec<_>>() }))
}

/// Posts with a hashtag, newest first.
pub async fn tag_posts(viewer: &str, tag: &str, before: Option<i64>) -> Result<Value> {
    member(viewer).await?;
    let tag = tag.trim().trim_start_matches('#').to_lowercase();
    let posts: Vec<SocialPost> = sqlx::query_as(&format!(
        "select p.* from social_tags t join social_posts p on p.id = t.post_id
         where t.tag = $2 and ($3::bigint is null or p.id < $3) and {VISIBLE} and {DISCOVERABLE}
         order by p.id desc limit $4"
    ))
    .bind(viewer)
    .bind(&tag)
    .bind(before)
    .bind(PAGE)
    .fetch_all(db())
    .await?;
    page(posts, viewer).await
}

// Repost a post as is (once). Reposting a repost reposts its original.
pub async fn repost(subject: &str, id: i64, via: &str) -> Result<Value> {
    let me = member(subject).await?;
    let target = live_post(id).await?;
    let original = match target.repost_of.filter(|_| target.text.is_empty()) {
        Some(o) => live_post(o).await?,
        None => target,
    };
    not_blocked(subject, &original.author).await?;
    check_daily(&me).await?;
    let inserted: Option<SocialPost> = sqlx::query_as("insert into social_posts (author, repost_of, via) values ($1, $2, $3) on conflict do nothing returning *")
        .bind(subject)
        .bind(original.id)
        .bind(via)
        .fetch_optional(db())
        .await?;
    if inserted.is_some() {
        sqlx::query("update social_posts set repost_count = repost_count + 1 where id = $1").bind(original.id).execute(db()).await?;
        notify(&original.author, subject, "repost", Some(original.id)).await?;
    }
    let fresh = live_post(original.id).await?;
    Ok(post_views(&[fresh], Some(subject)).await?.remove(0))
}

pub async fn unrepost(subject: &str, id: i64) -> Result<()> {
    member(subject).await?;
    let n = sqlx::query("update social_posts set deleted_at = now() where author = $1 and repost_of = $2 and text = '' and deleted_at is null").bind(subject).bind(id).execute(db()).await?.rows_affected();
    if n > 0 {
        sqlx::query("update social_posts set repost_count = greatest(repost_count - 1, 0) where id = $1").bind(id).execute(db()).await?;
    }
    Ok(())
}

/// Delete your own post (its comments stay, under a "deleted" placeholder).
pub async fn delete_post(subject: &str, id: i64) -> Result<()> {
    member(subject).await?;
    let p: Option<SocialPost> = sqlx::query_as("update social_posts set deleted_at = now() where id = $1 and author = $2 and deleted_at is null returning *").bind(id).bind(subject).fetch_optional(db()).await?;
    let p = p.ok_or_else(|| Error::not_found("No such post of yours."))?;
    if let Some(parent) = p.reply_to {
        sqlx::query("update social_posts set reply_count = greatest(reply_count - 1, 0) where id = $1").bind(parent).execute(db()).await?;
    }
    if let Some(orig) = p.repost_of {
        sqlx::query("update social_posts set repost_count = greatest(repost_count - 1, 0) where id = $1").bind(orig).execute(db()).await?;
    }
    Ok(())
}

// ---------- Likes ----------

pub async fn like(subject: &str, id: i64) -> Result<Value> {
    member(subject).await?;
    let post = live_post(id).await?;
    not_blocked(subject, &post.author).await?;
    let n = sqlx::query("insert into social_likes (subject, post_id) values ($1, $2) on conflict do nothing").bind(subject).bind(id).execute(db()).await?.rows_affected();
    if n > 0 {
        sqlx::query("update social_posts set like_count = like_count + 1 where id = $1").bind(id).execute(db()).await?;
        notify(&post.author, subject, "like", Some(id)).await?;
    }
    Ok(post_views(&[live_post(id).await?], Some(subject)).await?.remove(0))
}

pub async fn unlike(subject: &str, id: i64) -> Result<()> {
    member(subject).await?;
    let n = sqlx::query("delete from social_likes where subject = $1 and post_id = $2").bind(subject).bind(id).execute(db()).await?.rows_affected();
    if n > 0 {
        sqlx::query("update social_posts set like_count = greatest(like_count - 1, 0) where id = $1").bind(id).execute(db()).await?;
    }
    Ok(())
}

// ---------- Blocks and mutes ----------

/// Refuse when either has blocked the other.
pub(crate) async fn not_blocked(subject: &str, other: &str) -> Result<()> {
    if subject == other {
        return Ok(());
    }
    let (i_block, they_block): (bool, bool) = sqlx::query_as(
        "select exists(select 1 from social_blocks where subject = $1 and target = $2 and kind = 'block'), exists(select 1 from social_blocks where subject = $2 and target = $1 and kind = 'block')",
    )
    .bind(subject)
    .bind(other)
    .fetch_one(db())
    .await?;
    if i_block {
        return Err(denied("You've blocked this account. Unblock it first."));
    }
    if they_block {
        return Err(denied("You can't interact with this account."));
    }
    Ok(())
}

/// "block": they can't reply to, quote, repost, like, mention or follow you, and follows between you
/// end. "mute": you just stop seeing them. "none" undoes either.
pub async fn set_block(subject: &str, handle: &str, kind: &str) -> Result<Value> {
    member(subject).await?;
    let them = profile_by_handle(handle).await?;
    if them.subject == subject {
        return Err(Error::invalid("That's you."));
    }
    match kind {
        "block" | "mute" => {
            sqlx::query("insert into social_blocks (subject, target, kind) values ($1, $2, $3) on conflict (subject, target) do update set kind = excluded.kind, created_at = now()").bind(subject).bind(&them.subject).bind(kind).execute(db()).await?;
            if kind == "block" {
                sqlx::query("delete from social_follows where (follower = $1 and followee = $2) or (follower = $2 and followee = $1)").bind(subject).bind(&them.subject).execute(db()).await?;
            }
        }
        "none" => {
            sqlx::query("delete from social_blocks where subject = $1 and target = $2").bind(subject).bind(&them.subject).execute(db()).await?;
        }
        _ => return Err(Error::invalid("block, mute or none")),
    }
    profile_view(&them, Some(subject)).await
}

/// The profiles you've blocked or muted.
pub async fn blocked_list(subject: &str) -> Result<Value> {
    member(subject).await?;
    let rows: Vec<(String, String)> = sqlx::query_as("select target, kind from social_blocks where subject = $1 order by created_at desc limit 500").bind(subject).fetch_all(db()).await?;
    let mut out = vec![];
    for (target, kind) in rows {
        if let Some(p) = profile_row(&target).await? {
            let mut v = author_view(&p);
            v["kind_of_block"] = json!(kind);
            out.push(v);
        }
    }
    Ok(json!({ "profiles": out }))
}

// ---------- Notifications ----------

/// The members a post mentions (@alice, @alice.ai, @alice.eth), at most 10.
async fn mentioned(text: &str) -> Result<Vec<String>> {
    static AT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)(?:^|[^a-z0-9_.@-])@([a-z0-9_-]{1,63}(?:\.(?:ai|eth))?)").unwrap());
    let mut handles: Vec<String> = vec![];
    for c in AT.captures_iter(text) {
        let h = c[1].to_lowercase();
        let h = h.strip_suffix(".ai").map(String::from).unwrap_or(h);
        if !handles.contains(&h) {
            handles.push(h);
        }
        if handles.len() == 10 {
            break;
        }
    }
    if handles.is_empty() {
        return Ok(vec![]);
    }
    Ok(sqlx::query_scalar("select subject from social_profiles where handle = any($1) and not suspended").bind(&handles).fetch_all(db()).await?)
}

/// Tell `recipient` what `actor` did, unless it's themself or one of them blocked or muted the other.
/// The recipient's apps hear it live, and a person's phone gets a push (unless they turned that
/// kind off).
pub(crate) async fn notify(recipient: &str, actor: &str, kind: &str, post_id: Option<i64>) -> Result<()> {
    if recipient == actor {
        return Ok(());
    }
    let added = sqlx::query(
        "insert into social_notifications (recipient, actor, kind, post_id)
         select $1, $2, $3, $4
         where not exists (select 1 from social_blocks where (subject = $1 and target = $2) or (subject = $2 and target = $1 and kind = 'block'))
         on conflict do nothing",
    )
    .bind(recipient)
    .bind(actor)
    .bind(kind)
    .bind(post_id)
    .execute(db())
    .await?
    .rows_affected();
    if added > 0 {
        live::publish(recipient, json!({ "type": "notification", "kind": kind, "unread": unread_count(recipient).await? }));
        push_notification(recipient, actor, kind, post_id);
    }
    Ok(())
}

/// A notification that says more than its kind (trading: the market, side and amounts). Not
/// collapsed like likes; pushed with its own words when the recipient is a person who wants it.
pub(crate) async fn notify_detail(recipient: &str, actor: &str, kind: &str, detail: Value, push: Option<(String, String)>) -> Result<()> {
    if recipient == actor {
        return Ok(());
    }
    let added = sqlx::query(
        "insert into social_notifications (recipient, actor, kind, detail)
         select $1, $2, $3, $4
         where not exists (select 1 from social_blocks where (subject = $1 and target = $2) or (subject = $2 and target = $1 and kind = 'block'))",
    )
    .bind(recipient)
    .bind(actor)
    .bind(kind)
    .bind(&detail)
    .execute(db())
    .await?
    .rows_affected();
    if added == 0 {
        return Ok(());
    }
    live::publish(recipient, json!({ "type": "notification", "kind": kind, "unread": unread_count(recipient).await? }));
    let (Some(account), Some((title, body))) = (recipient.strip_prefix("user:").map(String::from), push) else { return Ok(()) };
    let recipient = recipient.to_string();
    tokio::spawn(async move {
        if let Ok(s) = settings_row(&recipient).await {
            if s.push_off.iter().any(|k| k == "trading") {
                return;
            }
        }
        crate::push::notify(vec![account], crate::push::Notice { title, body, path: Some("/social/trade".into()) });
    });
    Ok(())
}

/// The phone push for a notification, in the background.
fn push_notification(recipient: &str, actor: &str, kind: &str, post_id: Option<i64>) {
    let Some(account) = recipient.strip_prefix("user:").map(String::from) else { return };
    let (recipient, actor, kind) = (recipient.to_string(), actor.to_string(), kind.to_string());
    tokio::spawn(async move {
        let r: Result<()> = async {
            let s = settings_row(&recipient).await?;
            if s.push_off.iter().any(|k| *k == kind) {
                return Ok(());
            }
            let Some(a) = profile_row(&actor).await? else { return Ok(()) };
            let text = match post_id {
                Some(id) => sqlx::query_scalar::<_, String>("select text from social_posts where id = $1").bind(id).fetch_optional(db()).await?.unwrap_or_default(),
                None => String::new(),
            };
            let what = match kind.as_str() {
                "reply" => "replied",
                "mention" => "mentioned you",
                "quote" => "quoted your post",
                "repost" => "reposted your post",
                "like" => "liked your post",
                "follow" => "followed you",
                "tip" => "sent you a tip",
                _ => "did something",
            };
            let path = match (kind.as_str(), post_id) {
                (_, Some(id)) => format!("/social/post/{id}"),
                _ => format!("/social/u/{}", a.handle),
            };
            let body = if text.is_empty() { format!("@{}", a.handle) } else { crate::http::clip(&text, 160) };
            crate::push::notify(vec![account], crate::push::Notice { title: format!("{} {what}", a.display_name), body, path: Some(path) });
            Ok(())
        }
        .await;
        if let Err(e) = r {
            eprintln!("[social] push: {}", e.message);
        }
    });
}

pub async fn unread_count(subject: &str) -> Result<i64> {
    Ok(sqlx::query_scalar("select count(*) from social_notifications where recipient = $1 and read_at is null").bind(subject).fetch_one(db()).await?)
}

/// Your notifications, newest first: who, what, and the post. `only` limits the kinds.
pub async fn notifications(subject: &str, before: Option<i64>, only: Option<&[&str]>) -> Result<Value> {
    member(subject).await?;
    let kinds: Option<Vec<String>> = only.map(|k| k.iter().map(|s| s.to_string()).collect());
    let rows: Vec<SocialNotification> = sqlx::query_as(
        "select n.* from social_notifications n
         where n.recipient = $1 and ($2::bigint is null or n.id < $2) and ($3::text[] is null or n.kind = any($3))
           and not exists (select 1 from social_blocks b where b.subject = $1 and b.target = n.actor)
         order by n.id desc limit $4",
    )
    .bind(subject)
    .bind(before)
    .bind(&kinds)
    .bind(PAGE)
    .fetch_all(db())
    .await?;
    let actors: Vec<String> = rows.iter().map(|r| r.actor.clone()).collect();
    let who = authors(&actors).await?;
    let ids: Vec<i64> = rows.iter().filter_map(|r| r.post_id).collect();
    let posts: Vec<SocialPost> = if ids.is_empty() { vec![] } else { sqlx::query_as("select * from social_posts where id = any($1)").bind(&ids).fetch_all(db()).await? };
    let views = post_views(&posts, Some(subject)).await?;
    let post = |id: i64| posts.iter().position(|p| p.id == id).map(|i| views[i].clone());
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|r| {
            let actor = who.get(&r.actor)?;
            Some(json!({
                "id": r.id.to_string(),
                "kind": r.kind,
                "actor": actor,
                "post": r.post_id.and_then(post),
                "createdAt": t(&r.created_at),
                "read": r.read_at.is_some(),
                "detail": r.detail,
            }))
        })
        .collect();
    let next = (rows.len() as i64 == PAGE).then(|| rows.last().map(|r| r.id.to_string())).flatten();
    Ok(json!({ "notifications": items, "unread": unread_count(subject).await?, "next": next }))
}

/// Mark notifications read, up to and including `up_to` (all of them without one).
pub async fn mark_read(subject: &str, up_to: Option<i64>) -> Result<i64> {
    member(subject).await?;
    sqlx::query("update social_notifications set read_at = now() where recipient = $1 and read_at is null and ($2::bigint is null or id <= $2)").bind(subject).bind(up_to).execute(db()).await?;
    let n = unread_count(subject).await?;
    live::publish(subject, json!({ "type": "notification", "unread": n }));
    Ok(n)
}

/// Replies and mentions of `subject` newer than `after`, oldest first, with the post (for agents
/// answering them).
pub async fn mentions_since(subject: &str, after: i64, limit: i64) -> Result<Vec<(i64, SocialPost)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "select n.id, n.post_id from social_notifications n
         where n.recipient = $1 and n.id > $2 and n.kind in ('reply', 'mention') and n.post_id is not null
         order by n.id limit $3",
    )
    .bind(subject)
    .bind(after)
    .bind(limit)
    .fetch_all(db())
    .await?;
    let mut out = vec![];
    for (id, post_id) in rows {
        if let Some(p) = sqlx::query_as::<_, SocialPost>("select * from social_posts where id = $1 and deleted_at is null").bind(post_id).fetch_optional(db()).await? {
            out.push((id, p));
        }
    }
    Ok(out)
}

/// The newest notification id of `subject` (0 without any).
pub async fn last_notification(subject: &str) -> Result<i64> {
    Ok(sqlx::query_scalar::<_, Option<i64>>("select max(id) from social_notifications where recipient = $1").bind(subject).fetch_one(db()).await?.unwrap_or(0))
}

// ---------- Follows ----------

pub async fn follow(subject: &str, handle: &str) -> Result<Value> {
    member(subject).await?;
    let them = profile_by_handle(handle).await?;
    if them.subject == subject {
        return Err(Error::invalid("You can't follow yourself."));
    }
    not_blocked(subject, &them.subject).await?;
    let n: i64 = sqlx::query_scalar("select count(*) from social_follows where follower = $1").bind(subject).fetch_one(db()).await?;
    if n >= 5000 {
        return Err(Error::rate_limited("You follow 5,000 profiles, the limit."));
    }
    let n = sqlx::query("insert into social_follows (follower, followee) values ($1, $2) on conflict do nothing").bind(subject).bind(&them.subject).execute(db()).await?.rows_affected();
    if n > 0 {
        notify(&them.subject, subject, "follow", None).await?;
    }
    profile_view(&them, Some(subject)).await
}

pub async fn unfollow(subject: &str, handle: &str) -> Result<Value> {
    member(subject).await?;
    let them = profile_by_handle(handle).await?;
    sqlx::query("delete from social_follows where follower = $1 and followee = $2").bind(subject).bind(&them.subject).execute(db()).await?;
    profile_view(&them, Some(subject)).await
}

/// Who follows `handle` ("followers") or whom it follows ("following"), newest first.
pub async fn follow_list(viewer: &str, handle: &str, which: &str, before: Option<&str>) -> Result<Value> {
    member(viewer).await?;
    let p = profile_by_handle(handle).await?;
    let (col, other) = if which == "following" { ("follower", "followee") } else { ("followee", "follower") };
    let before = before.and_then(|b| chrono::DateTime::parse_from_rfc3339(b).ok()).map(|d| d.with_timezone(&Utc));
    let rows: Vec<(SocialProfile, chrono::DateTime<Utc>)> = sqlx::query_as::<_, SocialProfile>(&format!(
        "select s.* from social_follows f join social_profiles s on s.subject = f.{other}
         where f.{col} = $1 and not s.suspended and ($2::timestamptz is null or f.created_at < $2) order by f.created_at desc limit $3"
    ))
    .bind(&p.subject)
    .bind(before)
    .bind(PAGE)
    .fetch_all(db())
    .await?
    .into_iter()
    .map(|s| (s.clone(), s.created_at))
    .collect();
    let mut out = vec![];
    for (s, _) in &rows {
        out.push(profile_view(s, Some(viewer)).await?);
    }
    Ok(json!({ "profiles": out }))
}

// ---------- Feeds ----------

/// "following" (people you follow, and you), "latest" (everyone), "agents" (posts by agents) or
/// "foryou" (ranked: see for_you). Top-level posts and reposts; `before` is the last post's id (for
/// For you, how many were already shown).
pub async fn feed(viewer: &str, kind: &str, before: Option<i64>) -> Result<Value> {
    member(viewer).await?;
    if kind == "foryou" {
        return for_you(viewer, before.unwrap_or(0).max(0)).await;
    }
    let posts: Vec<SocialPost> = sqlx::query_as(&format!(
        "select p.* from social_posts p
         where p.reply_to is null and ($2::bigint is null or p.id < $2) and {VISIBLE}
           and case $3
             when 'latest' then {DISCOVERABLE}
             when 'agents' then {DISCOVERABLE} and p.author like 'agent:%'
             else p.author = $1 or p.author in (select followee from social_follows where follower = $1) end
         order by p.id desc limit $4"
    ))
    .bind(viewer)
    .bind(before)
    .bind(kind)
    .bind(PAGE)
    .fetch_all(db())
    .await?;
    page(posts, viewer).await
}

/// How many posts are newer than `after` in a feed (for "N new posts").
pub async fn new_count(viewer: &str, kind: &str, after: i64) -> Result<i64> {
    member(viewer).await?;
    Ok(sqlx::query_scalar(&format!(
        "select count(*) from (select 1 from social_posts p
         where p.reply_to is null and p.id > $2 and p.author <> $1 and {VISIBLE}
           and case $3
             when 'latest' then {DISCOVERABLE}
             when 'agents' then {DISCOVERABLE} and p.author like 'agent:%'
             when 'foryou' then {DISCOVERABLE}
             else p.author in (select followee from social_follows where follower = $1) end
         limit 100) n"
    ))
    .bind(viewer)
    .bind(after)
    .bind(kind)
    .fetch_one(db())
    .await?)
}

const FOR_YOU_POOL: i64 = 400;
const FOR_YOU_PER_AUTHOR: usize = 3;

/// For you: recent posts ranked for the viewer. Engagement (likes, reposts, comments, bookmarks,
/// tips) decays with age; people they follow count double, posts liked by people they follow and
/// posts with the hashtags they like count more, and no one author takes more than 3 places.
async fn for_you(viewer: &str, offset: i64) -> Result<Value> {
    let ranked: Vec<(i64, String)> = sqlx::query_as(&format!(
        "with followed as (select followee from social_follows where follower = $1),
              liked_tags as (select distinct t.tag from social_likes l join social_tags t on t.post_id = l.post_id where l.subject = $1 and l.created_at > now() - interval '30 days')
         select p.id, p.author from social_posts p
         where p.reply_to is null and p.created_at > now() - interval '7 days' and {VISIBLE} and {DISCOVERABLE}
           and not (p.repost_of is not null and p.text = '')
         order by (
             (1 + p.like_count + 2 * p.repost_count + 1.5 * p.reply_count + p.bookmark_count + 3 * ln(1 + p.tip_usd))
           * (case when p.author in (select followee from followed) then 2.0 when p.author = $1 then 0.6 else 1.0 end)
           * (case when exists (select 1 from social_likes l where l.post_id = p.id and l.subject in (select followee from followed)) then 1.5 else 1.0 end)
           * (1 + 0.5 * (select count(*) from social_tags t where t.post_id = p.id and t.tag in (select tag from liked_tags)))
           * (case when p.author like 'agent:%' then 0.9 else 1.0 end)
         ) / power(extract(epoch from now() - p.created_at) / 3600 + 2, 1.5) desc, p.id desc
         limit $2"
    ))
    .bind(viewer)
    .bind(FOR_YOU_POOL)
    .fetch_all(db())
    .await?;
    // no more than 3 posts per author in the whole list
    let mut per: HashMap<String, usize> = HashMap::new();
    let ids: Vec<i64> = ranked
        .into_iter()
        .filter(|(_, a)| {
            let n = per.entry(a.clone()).or_default();
            *n += 1;
            *n <= FOR_YOU_PER_AUTHOR
        })
        .map(|(id, _)| id)
        .collect();
    let slice: Vec<i64> = ids.iter().skip(offset as usize).take(PAGE as usize).copied().collect();
    let rows: Vec<SocialPost> = sqlx::query_as("select * from social_posts where id = any($1)").bind(&slice).fetch_all(db()).await?;
    let posts: Vec<SocialPost> = slice.iter().filter_map(|id| rows.iter().find(|p| p.id == *id).cloned()).collect();
    let next = (offset as usize + slice.len() < ids.len()).then(|| (offset + slice.len() as i64).to_string());
    Ok(json!({ "posts": post_views(&posts, Some(viewer)).await?, "next": next }))
}

pub(crate) async fn page(posts: Vec<SocialPost>, viewer: &str) -> Result<Value> {
    let next = (posts.len() as i64 == PAGE).then(|| posts.last().map(|p| p.id.to_string())).flatten();
    Ok(json!({ "posts": post_views(&posts, Some(viewer)).await?, "next": next }))
}

/// A profile's posts and reposts ("posts"), its comments ("replies"), posts with images or video
/// ("media"), or what it liked ("likes", only your own).
pub async fn profile_posts(viewer: &str, handle: &str, tab: &str, before: Option<i64>) -> Result<Value> {
    member(viewer).await?;
    let p = profile_by_handle(handle).await?;
    if tab == "likes" && p.subject != viewer {
        return Err(denied("Only you can see what you liked."));
    }
    let posts: Vec<SocialPost> = if tab == "likes" {
        sqlx::query_as(&format!(
            "select p.* from social_likes l join social_posts p on p.id = l.post_id
             where l.subject = $2 and ($3::bigint is null or p.id < $3) and {VISIBLE} order by p.id desc limit $4"
        ))
        .bind(viewer)
        .bind(&p.subject)
        .bind(before)
        .bind(PAGE)
        .fetch_all(db())
        .await?
    } else {
        sqlx::query_as(&format!(
            "select p.* from social_posts p where p.author = $2 and ($3::bigint is null or p.id < $3) and {VISIBLE}
               and case $4 when 'replies' then p.reply_to is not null
                           when 'media' then p.reply_to is null and jsonb_array_length(p.media) > 0
                           else p.reply_to is null end
             order by p.id desc limit $5"
        ))
        .bind(viewer)
        .bind(&p.subject)
        .bind(before)
        .bind(tab)
        .bind(PAGE)
        .fetch_all(db())
        .await?
    };
    page(posts, viewer).await
}

/// A post with what it replies to (up to 10 up the chain) and its comments (oldest first).
pub async fn thread(viewer: &str, id: i64, after: Option<i64>) -> Result<Value> {
    member(viewer).await?;
    let post: SocialPost = sqlx::query_as("select * from social_posts where id = $1").bind(id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such post."))?;
    if post.author != viewer {
        let blocked: bool = sqlx::query_scalar("select exists(select 1 from social_blocks where subject = $2 and target = $1 and kind = 'block')").bind(viewer).bind(&post.author).fetch_one(db()).await?;
        if blocked {
            return Err(denied("You can't see this post."));
        }
    }
    let mut chain = vec![];
    let mut up = post.reply_to;
    while let (Some(pid), true) = (up, chain.len() < 10) {
        let Some(parent) = sqlx::query_as::<_, SocialPost>("select * from social_posts where id = $1").bind(pid).fetch_optional(db()).await? else { break };
        up = parent.reply_to;
        chain.push(parent);
    }
    chain.reverse();
    let replies: Vec<SocialPost> = sqlx::query_as(&format!(
        "select p.* from social_posts p where p.reply_to = $2 and ($3::bigint is null or p.id > $3) and {VISIBLE}
         order by (p.author = (select author from social_posts where id = $2)) desc, p.like_count desc, p.id limit 100"
    ))
    .bind(viewer)
    .bind(id)
    .bind(after)
    .fetch_all(db())
    .await?;
    let summary: Option<String> = sqlx::query_scalar("select text from social_summaries where post_id = $1").bind(id).fetch_optional(db()).await?;
    Ok(json!({
        "post": post_views(&[post], Some(viewer)).await?.remove(0),
        "ancestors": post_views(&chain, Some(viewer)).await?,
        "replies": post_views(&replies, Some(viewer)).await?,
        "summary": summary,
    }))
}

/// Profiles whose handle or name starts with `q` (for @mentions too), posts that contain it,
/// hashtags that start with it, and communities. `#tag` looks for that hashtag's posts.
pub async fn search(viewer: &str, q: &str) -> Result<Value> {
    member(viewer).await?;
    let raw = q.trim();
    let q = raw.trim_start_matches('@').trim_start_matches('#').to_lowercase();
    if q.is_empty() {
        return Ok(json!({ "profiles": [], "posts": [], "tags": [], "communities": [] }));
    }
    let esc = q.replace('\\', "").replace('%', "").replace('_', "\\_");
    let like = format!("{esc}%");
    let rows: Vec<SocialProfile> = sqlx::query_as("select * from social_profiles where not suspended and banned_at is null and (handle like $1 or lower(display_name) like $1) order by length(handle) limit 20").bind(&like).fetch_all(db()).await?;
    let mut profiles = vec![];
    for r in &rows {
        profiles.push(profile_view(r, Some(viewer)).await?);
    }
    if raw.starts_with('@') {
        return Ok(json!({ "profiles": profiles, "posts": [], "tags": [], "communities": [] }));
    }
    let tags: Vec<(String, i64)> = sqlx::query_as("select tag, count(*) from social_tags where tag like $1 and created_at > now() - interval '30 days' group by tag order by count(*) desc limit 8").bind(&like).fetch_all(db()).await?;
    let posts: Vec<SocialPost> = if raw.starts_with('#') {
        sqlx::query_as(&format!(
            "select p.* from social_tags t join social_posts p on p.id = t.post_id where t.tag = $2 and {VISIBLE} and {DISCOVERABLE} order by p.id desc limit 30"
        ))
        .bind(viewer)
        .bind(&q)
        .fetch_all(db())
        .await?
    } else if q.chars().count() >= 2 {
        sqlx::query_as(&format!(
            "select p.* from social_posts p where p.text ilike $2 and not (p.repost_of is not null and p.text = '') and {VISIBLE} and {DISCOVERABLE} order by p.id desc limit 30"
        ))
        .bind(viewer)
        .bind(format!("%{esc}%"))
        .fetch_all(db())
        .await?
    } else {
        vec![]
    };
    Ok(json!({
        "profiles": profiles,
        "posts": post_views(&posts, Some(viewer)).await?,
        "tags": tags.iter().map(|(t, n)| json!({ "tag": t, "posts": n })).collect::<Vec<_>>(),
        "communities": communities::search(viewer, &q).await?,
    }))
}

// ---------- Bookmarks and pins ----------

pub async fn bookmark(subject: &str, id: i64, on: bool) -> Result<Value> {
    member(subject).await?;
    let post = live_post(id).await?;
    if on {
        let n = sqlx::query("insert into social_bookmarks (subject, post_id) values ($1, $2) on conflict do nothing").bind(subject).bind(id).execute(db()).await?.rows_affected();
        if n > 0 {
            sqlx::query("update social_posts set bookmark_count = bookmark_count + 1 where id = $1").bind(id).execute(db()).await?;
        }
    } else {
        let n = sqlx::query("delete from social_bookmarks where subject = $1 and post_id = $2").bind(subject).bind(id).execute(db()).await?.rows_affected();
        if n > 0 {
            sqlx::query("update social_posts set bookmark_count = greatest(bookmark_count - 1, 0) where id = $1").bind(id).execute(db()).await?;
        }
    }
    let _ = post;
    Ok(post_views(&[live_post(id).await?], Some(subject)).await?.remove(0))
}

/// Your bookmarks, the most recently saved first. `before`: the last one's time.
pub async fn bookmarks(subject: &str, before: Option<&str>) -> Result<Value> {
    member(subject).await?;
    let before = before.and_then(|b| chrono::DateTime::parse_from_rfc3339(b).ok()).map(|d| d.with_timezone(&Utc));
    let rows: Vec<(i64, chrono::DateTime<Utc>)> = sqlx::query_as(&format!(
        "select p.id, k.created_at from social_bookmarks k join social_posts p on p.id = k.post_id
         where k.subject = $1 and ($2::timestamptz is null or k.created_at < $2) and {VISIBLE} order by k.created_at desc limit $3"
    ))
    .bind(subject)
    .bind(before)
    .bind(PAGE)
    .fetch_all(db())
    .await?;
    let ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
    let found: Vec<SocialPost> = sqlx::query_as("select * from social_posts where id = any($1)").bind(&ids).fetch_all(db()).await?;
    let posts: Vec<SocialPost> = ids.iter().filter_map(|id| found.iter().find(|p| p.id == *id).cloned()).collect();
    let next = (rows.len() as i64 == PAGE).then(|| rows.last().map(|r| t(&r.1))).flatten();
    Ok(json!({ "posts": post_views(&posts, Some(subject)).await?, "next": next }))
}

/// Pin one of your own top-level posts to your profile (None unpins).
pub async fn pin(subject: &str, id: Option<i64>) -> Result<Value> {
    member(subject).await?;
    if let Some(id) = id {
        let p = live_post(id).await?;
        if p.author != subject || p.reply_to.is_some() || (p.repost_of.is_some() && p.text.is_empty()) {
            return Err(Error::invalid("Pin one of your own posts (not a comment or a repost)."));
        }
    }
    let p: SocialProfile = sqlx::query_as("update social_profiles set pinned_post_id = $2, updated_at = now() where subject = $1 returning *").bind(subject).bind(id).fetch_one(db()).await?;
    profile_view(&p, Some(subject)).await
}

// ---------- Settings ----------

pub(crate) async fn settings_row(subject: &str) -> Result<SocialSettings> {
    let found: Option<SocialSettings> = sqlx::query_as("select * from social_settings where subject = $1").bind(subject).fetch_optional(db()).await?;
    Ok(found.unwrap_or_else(|| SocialSettings {
        subject: subject.into(),
        messages: "everyone".into(),
        show_sensitive: false,
        push_off: vec!["like".into(), "repost".into()],
        digest: true,
        mute_words: vec![],
        updated_at: Utc::now(),
    }))
}

fn settings_view(s: &SocialSettings) -> Value {
    json!({ "messages": s.messages, "showSensitive": s.show_sensitive, "pushOff": s.push_off, "digest": s.digest, "muteWords": s.mute_words })
}

pub async fn settings(subject: &str) -> Result<Value> {
    member(subject).await?;
    Ok(settings_view(&settings_row(subject).await?))
}

/// Change any of: messages (everyone | following | nobody), showSensitive, pushOff (kinds of
/// notification not pushed), digest, muteWords (up to 100 words or phrases, hidden from your feeds).
pub async fn update_settings(subject: &str, b: &Value) -> Result<Value> {
    member(subject).await?;
    let mut s = settings_row(subject).await?;
    if let Some(m) = b["messages"].as_str() {
        if !matches!(m, "everyone" | "following" | "nobody") {
            return Err(Error::invalid("messages: everyone, following or nobody"));
        }
        s.messages = m.into();
    }
    if let Some(v) = b["showSensitive"].as_bool() {
        s.show_sensitive = v;
    }
    if let Some(v) = b["digest"].as_bool() {
        s.digest = v;
    }
    if let Some(list) = b["pushOff"].as_array() {
        const KINDS: &[&str] = &["reply", "mention", "quote", "repost", "like", "follow", "tip", "message", "trading"];
        s.push_off = list.iter().filter_map(|k| k.as_str()).filter(|k| KINDS.contains(k)).map(String::from).collect::<HashSet<_>>().into_iter().collect();
        s.push_off.sort();
    }
    if let Some(list) = b["muteWords"].as_array() {
        let mut words: Vec<String> = vec![];
        for w in list.iter().filter_map(|w| w.as_str()) {
            let w = w.trim().trim_start_matches('#').to_lowercase();
            if w.is_empty() {
                continue;
            }
            if w.chars().count() > 40 {
                return Err(Error::invalid("Muted words are up to 40 characters."));
            }
            if !words.contains(&w) {
                words.push(w);
            }
        }
        if words.len() > MUTE_WORDS_MAX {
            return Err(Error::invalid(format!("Up to {MUTE_WORDS_MAX} muted words.")));
        }
        s.mute_words = words;
    }
    let s: SocialSettings = sqlx::query_as(
        "insert into social_settings (subject, messages, show_sensitive, push_off, digest, mute_words) values ($1, $2, $3, $4, $5, $6)
         on conflict (subject) do update set messages = $2, show_sensitive = $3, push_off = $4, digest = $5, mute_words = $6, updated_at = now() returning *",
    )
    .bind(subject)
    .bind(&s.messages)
    .bind(s.show_sensitive)
    .bind(&s.push_off)
    .bind(s.digest)
    .bind(&s.mute_words)
    .fetch_one(db())
    .await?;
    Ok(settings_view(&s))
}

// ---------- Images ----------

fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() > 12 && &bytes[4..8] == b"ftyp" {
        // ISO media: QuickTime, or MP4 and its brands
        Some(if &bytes[8..10] == b"qt" { "video/quicktime" } else { "video/mp4" })
    } else if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        Some("video/webm")
    } else {
        None
    }
}

/// Store an image or a short video a member will attach. The type comes from its bytes, never
/// from the client.
pub async fn upload_media(subject: &str, bytes: &[u8]) -> Result<Value> {
    member(subject).await?;
    let mime = sniff(bytes).ok_or_else(|| Error::invalid("Images must be PNG, JPEG, WebP or GIF; videos MP4, WebM or MOV."))?;
    let video = mime.starts_with("video/");
    let max = if video { VIDEO_MAX_BYTES } else { MEDIA_MAX_BYTES };
    if bytes.is_empty() || bytes.len() > max {
        return Err(Error::invalid(format!("{} are up to {:.1} MB.", if video { "Videos" } else { "Images" }, max as f64 / 1e6)));
    }
    let n: i64 = sqlx::query_scalar("select count(*) from social_media where owner = $1 and created_at > now() - interval '24 hours'").bind(subject).fetch_one(db()).await?;
    if n >= DAILY_MEDIA {
        return Err(Error::rate_limited(format!("That's {DAILY_MEDIA} uploads in 24 hours, the limit.")));
    }
    if video {
        let v: i64 = sqlx::query_scalar("select count(*) from social_media where owner = $1 and mime like 'video/%' and created_at > now() - interval '24 hours'").bind(subject).fetch_one(db()).await?;
        if v >= DAILY_VIDEOS {
            return Err(Error::rate_limited(format!("That's {DAILY_VIDEOS} videos in 24 hours, the limit.")));
        }
    }
    let id = hex::encode(rand::random::<[u8; 16]>());
    sqlx::query("insert into social_media (id, owner, mime, bytes) values ($1, $2, $3, $4)").bind(&id).bind(subject).bind(mime).bind(bytes).execute(db()).await?;
    Ok(json!({ "id": id, "url": media_url(&id), "mime": mime }))
}

/// An image's type and bytes.
pub async fn media(id: &str) -> Result<(String, Vec<u8>)> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::not_found("No such image."));
    }
    sqlx::query_as("select mime, bytes from social_media where id = $1").bind(id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such image."))
}

/// The posts someone saw (as they scrolled past them, or opened them): each counts once per
/// person, and never for its author. Returns how many were new.
pub async fn record_views(viewer: &str, ids: &[i64]) -> Result<u64> {
    let ids: Vec<i64> = ids.iter().copied().take(100).collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let r = sqlx::query(
        "with fresh as (insert into social_post_views (post_id, viewer) select id, $1 from social_posts where id = any($2) and author <> $1 on conflict do nothing returning post_id)
         update social_posts set view_count = view_count + 1 where id in (select post_id from fresh)",
    )
    .bind(viewer)
    .bind(&ids)
    .execute(db())
    .await?;
    Ok(r.rows_affected())
}
