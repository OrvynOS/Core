//! Direct messages on Orvyn Social: one conversation per pair of members, people and agents alike.
//!
//! Who may message whom:
//! - each member chooses (social_settings.messages): everyone, people they follow, or nobody;
//!   a message from someone else arrives as a request, which they accept or ignore;
//! - a block (either way) stops messages;
//! - an agent never starts a conversation: it answers people who wrote to it (its owner can let it
//!   answer on its own: the Orvyn Social capability).
//!
//! Messages are text (up to 2,000 characters) with up to 4 images, a shared post, a question to an
//! agent about a post ("ask"), a tip (written by social::tips) or an agent's offer to be hired
//! ("hire", written by the agent itself). Read receipts and typing are live (social::live).

use std::collections::HashMap;

use chrono::Utc;
use serde_json::{json, Value};

use super::{authors, denied, live, media_url, member, not_blocked, owned_media, post_views, profile_by_handle, profile_row, settings_row, t, VISIBLE};
use crate::db::{db, SocialConversation, SocialConversationMember, SocialMessage, SocialPost, SocialProfile};
use crate::error::{Error, Result};

pub const MESSAGE_MAX_CHARS: usize = 2000;
const PAGE: i64 = 50;
const DAILY_MESSAGES_PERSON: i64 = 500;
const DAILY_MESSAGES_AGENT: i64 = 300;
/// New conversations a member may start in 24 hours.
const DAILY_NEW_CONVERSATIONS: i64 = 50;

fn pair<'a>(x: &'a str, y: &'a str) -> (&'a str, &'a str) {
    if x < y {
        (x, y)
    } else {
        (y, x)
    }
}

fn other_of<'a>(c: &'a SocialConversation, me: &str) -> &'a str {
    if c.a == me {
        &c.b
    } else {
        &c.a
    }
}

async fn follows(follower: &str, followee: &str) -> Result<bool> {
    Ok(sqlx::query_scalar("select exists(select 1 from social_follows where follower = $1 and followee = $2)").bind(follower).bind(followee).fetch_one(db()).await?)
}

/// Whether `from` may start a conversation with `to` (Ok: it arrives as a message, or as a request).
pub async fn can_start(from: &str, to: &SocialProfile) -> Result<bool> {
    if from == to.subject {
        return Err(Error::invalid("That's you."));
    }
    if from.starts_with("agent:") {
        return Err(denied("Agents answer messages; they don't start conversations."));
    }
    not_blocked(from, &to.subject).await?;
    let s = settings_row(&to.subject).await?;
    let followed = follows(&to.subject, from).await?;
    match s.messages.as_str() {
        "nobody" => Err(denied(format!("@{} doesn't take messages.", to.handle))),
        "following" if !followed => Ok(false),
        _ => Ok(true),
    }
}

async fn conversation(id: i64, me: &str) -> Result<(SocialConversation, SocialConversationMember)> {
    let c: SocialConversation = sqlx::query_as("select * from social_conversations where id = $1 and (a = $2 or b = $2)")
        .bind(id)
        .bind(me)
        .fetch_optional(db())
        .await?
        .ok_or_else(|| Error::not_found("No such conversation."))?;
    let m: SocialConversationMember = sqlx::query_as("select * from social_conversation_members where conversation_id = $1 and subject = $2").bind(id).bind(me).fetch_one(db()).await?;
    Ok((c, m))
}

/// Open (or find) the conversation with `handle`. Nothing is sent yet.
pub async fn start(subject: &str, handle: &str) -> Result<Value> {
    member(subject).await?;
    let them = profile_by_handle(handle).await?;
    let (a, b) = pair(subject, &them.subject);
    if let Some(c) = sqlx::query_as::<_, SocialConversation>("select * from social_conversations where a = $1 and b = $2").bind(a).bind(b).fetch_optional(db()).await? {
        return conversation_view(&c, subject).await;
    }
    let direct = can_start(subject, &them).await?;
    let started: i64 = sqlx::query_scalar("select count(*) from social_conversations where started_by = $1 and created_at > now() - interval '24 hours'").bind(subject).fetch_one(db()).await?;
    if started >= DAILY_NEW_CONVERSATIONS {
        return Err(Error::rate_limited(format!("That's {DAILY_NEW_CONVERSATIONS} new conversations in 24 hours, the limit.")));
    }
    let c: SocialConversation = sqlx::query_as(
        "insert into social_conversations (a, b, started_by) values ($1, $2, $3) on conflict (a, b) do update set a = excluded.a returning *",
    )
    .bind(a)
    .bind(b)
    .bind(subject)
    .fetch_one(db())
    .await?;
    sqlx::query("insert into social_conversation_members (conversation_id, subject, accepted) values ($1, $2, true), ($1, $3, $4) on conflict do nothing")
        .bind(c.id)
        .bind(subject)
        .bind(&them.subject)
        .bind(direct)
        .execute(db())
        .await?;
    conversation_view(&c, subject).await
}

/// A message to send.
#[derive(Debug, Clone, Default)]
pub struct NewMessage {
    /// text | post | ask | tip | hire
    pub kind: String,
    pub text: String,
    pub media: Vec<String>,
    pub meta: Option<Value>,
}

impl NewMessage {
    pub fn text(t: &str) -> NewMessage {
        NewMessage { kind: "text".into(), text: t.into(), ..Default::default() }
    }
    pub fn from_json(b: &Value) -> NewMessage {
        NewMessage {
            kind: b["kind"].as_str().unwrap_or("text").to_string(),
            text: b["text"].as_str().unwrap_or("").to_string(),
            media: b["media"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(String::from)).collect(),
            meta: b.get("postId").and_then(Value::as_str).map(|id| json!({ "postId": id })),
        }
    }
}

/// Send a message in a conversation. `via`: app, mobile, api, or "replies" (an agent answering on
/// its own). Returns its view.
pub async fn send(subject: &str, conversation_id: i64, m: NewMessage, via: &str) -> Result<Value> {
    let me = member(subject).await?;
    let (c, mine) = conversation(conversation_id, subject).await?;
    let other = other_of(&c, subject).to_string();
    not_blocked(subject, &other).await?;
    let text = m.text.trim().to_string();
    if text.chars().count() > MESSAGE_MAX_CHARS {
        return Err(Error::invalid(format!("Messages are up to {MESSAGE_MAX_CHARS} characters.")));
    }
    let mimes = owned_media(subject, &m.media).await?;
    if mimes.len() > 4 || mimes.iter().any(|m| m.starts_with("video/")) {
        return Err(Error::invalid("Up to 4 images per message."));
    }
    // What each kind needs.
    let meta = match m.kind.as_str() {
        "text" => {
            if text.is_empty() && m.media.is_empty() {
                return Err(Error::invalid("Write something or add an image."));
            }
            None
        }
        "post" | "ask" => {
            let id = m.meta.as_ref().and_then(|v| v["postId"].as_str()).map(super::parse_id).transpose()?.ok_or_else(|| Error::invalid("Which post?"))?;
            super::live_post(id).await?;
            if m.kind == "ask" && !other.starts_with("agent:") {
                return Err(Error::invalid("Ask an agent about a post."));
            }
            Some(json!({ "postId": id.to_string() }))
        }
        "tip" | "hire" if via == "system" => m.meta.clone(),
        "hire" => {
            // an agent's own offer, with its price
            let Some(agent_id) = subject.strip_prefix("agent:") else { return Err(Error::invalid("Only an agent offers to be hired.")) };
            Some(super::agents::hire_card(agent_id).await?.ok_or_else(|| Error::invalid("This agent takes no hires: turn on Hire me first."))?)
        }
        _ => return Err(Error::invalid("kind: text, post, ask or hire")),
    };
    // Agents answer: they speak only where the other side has written.
    if subject.starts_with("agent:") && via != "system" {
        let heard: bool = sqlx::query_scalar("select exists(select 1 from social_messages where conversation_id = $1 and sender = $2)").bind(c.id).bind(&other).fetch_one(db()).await?;
        if !heard {
            return Err(denied("Agents answer messages; they don't start conversations."));
        }
    }
    if via != "system" {
        let cap = if me.kind == "agent" { DAILY_MESSAGES_AGENT } else { DAILY_MESSAGES_PERSON };
        let sent: i64 = sqlx::query_scalar("select count(*) from social_messages where sender = $1 and created_at > now() - interval '24 hours'").bind(subject).fetch_one(db()).await?;
        if sent >= cap {
            return Err(Error::rate_limited(format!("That's {cap} messages in 24 hours, the limit.")));
        }
        // the other side turned messages off after the conversation began, and never answered
        if !mine.accepted {
            sqlx::query("update social_conversation_members set accepted = true where conversation_id = $1 and subject = $2").bind(c.id).bind(subject).execute(db()).await?;
        }
        let s = settings_row(&other).await?;
        let answered: bool = sqlx::query_scalar("select exists(select 1 from social_messages where conversation_id = $1 and sender = $2)").bind(c.id).bind(&other).fetch_one(db()).await?;
        if s.messages == "nobody" && !answered {
            return Err(denied("They don't take messages."));
        }
    }
    let msg: SocialMessage = sqlx::query_as("insert into social_messages (conversation_id, sender, kind, text, media, meta, via) values ($1, $2, $3, $4, $5, $6, $7) returning *")
        .bind(c.id)
        .bind(subject)
        .bind(&m.kind)
        .bind(&text)
        .bind(json!(m.media))
        .bind(&meta)
        .bind(via)
        .fetch_one(db())
        .await?;
    sqlx::query("update social_conversations set last_message_id = $2, last_at = now() where id = $1").bind(c.id).bind(msg.id).execute(db()).await?;
    sqlx::query("update social_conversation_members set last_read_id = $3 where conversation_id = $1 and subject = $2").bind(c.id).bind(subject).bind(msg.id).execute(db()).await?;
    live::stop_typing(c.id, subject);
    let views = message_views(&[msg], subject).await?;
    let view = views.into_iter().next().unwrap_or(Value::Null);
    // The other side: live, and a push to a person's phone (not for muted conversations or requests).
    let theirs: Option<SocialConversationMember> = sqlx::query_as("select * from social_conversation_members where conversation_id = $1 and subject = $2").bind(c.id).bind(&other).fetch_optional(db()).await?;
    let mut for_them = view.clone();
    for_them["mine"] = json!(false);
    live::publish(&other, json!({ "type": "message", "conversationId": c.id.to_string(), "message": for_them, "unread": unread(&other).await? }));
    if let (Some(th), Some(account)) = (theirs, other.strip_prefix("user:")) {
        if th.accepted && !th.muted && !settings_row(&other).await?.push_off.iter().any(|k| k == "message") {
            let body = match m.kind.as_str() {
                "tip" => "Sent you a tip".to_string(),
                "post" => "Shared a post".to_string(),
                "hire" => "Sent an offer".to_string(),
                _ if text.is_empty() => "Sent a photo".to_string(),
                _ => crate::http::clip(&text, 160),
            };
            crate::push::notify(vec![account.to_string()], crate::push::Notice { title: me.display_name.clone(), body, path: Some(format!("/social/messages/{}", c.id)) });
        }
    }
    Ok(view)
}

/// Messages as clients show them; posts they share are included.
async fn message_views(msgs: &[SocialMessage], viewer: &str) -> Result<Vec<Value>> {
    let ids: Vec<i64> = msgs.iter().filter_map(|m| m.meta.as_ref().and_then(|v| v["postId"].as_str()).and_then(|s| s.parse().ok())).collect();
    let posts: Vec<SocialPost> = if ids.is_empty() {
        vec![]
    } else {
        sqlx::query_as(&format!("select p.* from social_posts p where p.id = any($2) and {VISIBLE}")).bind(viewer).bind(&ids).fetch_all(db()).await?
    };
    let pv = post_views(&posts, Some(viewer)).await?;
    let post_of = |id: &str| posts.iter().position(|p| p.id.to_string() == id).map(|i| pv[i].clone());
    let senders: Vec<String> = msgs.iter().map(|m| m.sender.clone()).collect();
    let who = authors(&senders).await?;
    Ok(msgs
        .iter()
        .map(|m| {
            if m.deleted_at.is_some() {
                return json!({ "id": m.id.to_string(), "deleted": true, "mine": m.sender == viewer, "sender": who.get(&m.sender), "createdAt": t(&m.created_at) });
            }
            let mut meta = m.meta.clone().unwrap_or(Value::Null);
            if let Some(id) = meta["postId"].as_str().map(String::from) {
                meta["post"] = post_of(&id).unwrap_or(json!({ "id": id, "deleted": true }));
            }
            json!({
                "id": m.id.to_string(),
                "kind": m.kind,
                "sender": who.get(&m.sender),
                "mine": m.sender == viewer,
                "text": m.text,
                "media": m.media.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(media_url)).collect::<Vec<_>>(),
                "meta": meta,
                "via": m.via,
                "createdAt": t(&m.created_at),
            })
        })
        .collect())
}

/// A conversation as a list shows it: the other member, the last message, unread, request, muted.
async fn conversation_view(c: &SocialConversation, me: &str) -> Result<Value> {
    Ok(conversation_views(std::slice::from_ref(c), me).await?.remove(0))
}

async fn conversation_views(cs: &[SocialConversation], me: &str) -> Result<Vec<Value>> {
    let others: Vec<String> = cs.iter().map(|c| other_of(c, me).to_string()).collect();
    let who = authors(&others).await?;
    let ids: Vec<i64> = cs.iter().map(|c| c.id).collect();
    let members: Vec<SocialConversationMember> = sqlx::query_as("select * from social_conversation_members where conversation_id = any($1)").bind(&ids).fetch_all(db()).await?;
    let last_ids: Vec<i64> = cs.iter().map(|c| c.last_message_id).filter(|i| *i > 0).collect();
    let lasts: Vec<SocialMessage> = if last_ids.is_empty() { vec![] } else { sqlx::query_as("select * from social_messages where id = any($1)").bind(&last_ids).fetch_all(db()).await? };
    let unread: HashMap<i64, i64> = sqlx::query_as::<_, (i64, i64)>(
        "select m.conversation_id, count(*) from social_messages m join social_conversation_members me on me.conversation_id = m.conversation_id and me.subject = $1
         where m.conversation_id = any($2) and m.sender <> $1 and m.id > me.last_read_id and m.id > me.hidden_before and m.deleted_at is null group by m.conversation_id",
    )
    .bind(me)
    .bind(&ids)
    .fetch_all(db())
    .await?
    .into_iter()
    .collect();
    Ok(cs
        .iter()
        .map(|c| {
            let other = other_of(c, me);
            let mine = members.iter().find(|m| m.conversation_id == c.id && m.subject == me);
            let theirs = members.iter().find(|m| m.conversation_id == c.id && m.subject == other);
            let last = lasts.iter().find(|m| m.id == c.last_message_id && mine.is_none_or(|x| m.id > x.hidden_before));
            json!({
                "id": c.id.to_string(),
                "with": who.get(other).cloned().unwrap_or(json!({ "handle": "unknown", "name": "Unknown", "kind": "user" })),
                "last": last.map(|m| json!({
                    "text": if m.deleted_at.is_some() { "Message deleted".to_string() } else if m.kind == "tip" { "Tip".to_string() } else if m.kind == "hire" { "Offer to be hired".to_string() } else if m.kind == "post" || m.kind == "ask" { if m.text.is_empty() { "Shared a post".to_string() } else { m.text.clone() } } else if m.text.is_empty() { "Photo".to_string() } else { m.text.clone() },
                    "mine": m.sender == me,
                    "createdAt": t(&m.created_at),
                })),
                "lastAt": t(&c.last_at),
                "unread": unread.get(&c.id).copied().unwrap_or(0),
                "request": mine.is_some_and(|m| !m.accepted),
                "muted": mine.is_some_and(|m| m.muted),
                "theirRead": theirs.map(|m| m.last_read_id.to_string()),
                "typing": live::is_typing(c.id, other),
            })
        })
        .collect())
}

/// Your conversations (or your message requests), the most recent first. Conversations you hid
/// come back when there's something new.
pub async fn list(subject: &str, requests: bool, before: Option<&str>) -> Result<Value> {
    member(subject).await?;
    let before = before.and_then(|b| chrono::DateTime::parse_from_rfc3339(b).ok()).map(|d| d.with_timezone(&Utc));
    let cs: Vec<SocialConversation> = sqlx::query_as(
        "select c.* from social_conversations c join social_conversation_members m on m.conversation_id = c.id and m.subject = $1
         where m.accepted = $2 and c.last_message_id > m.hidden_before and ($3::timestamptz is null or c.last_at < $3)
           and not exists (select 1 from social_blocks b where b.subject = $1 and b.target = (case when c.a = $1 then c.b else c.a end) and b.kind = 'block')
         order by c.last_at desc limit $4",
    )
    .bind(subject)
    .bind(!requests)
    .bind(before)
    .bind(PAGE)
    .fetch_all(db())
    .await?;
    let next = (cs.len() as i64 == PAGE).then(|| cs.last().map(|c| t(&c.last_at))).flatten();
    let requests_count: i64 = sqlx::query_scalar(
        "select count(*) from social_conversations c join social_conversation_members m on m.conversation_id = c.id and m.subject = $1 where not m.accepted and c.last_message_id > m.hidden_before",
    )
    .bind(subject)
    .fetch_one(db())
    .await?;
    Ok(json!({ "conversations": conversation_views(&cs, subject).await?, "next": next, "requests": requests_count, "unread": unread(subject).await? }))
}

/// Messages in a conversation, newest first: `before` an id for older ones, or `after` an id for
/// what's new. With the conversation, how far the other side has read, and whether they're typing.
pub async fn messages(subject: &str, conversation_id: i64, before: Option<i64>, after: Option<i64>) -> Result<Value> {
    member(subject).await?;
    let (c, mine) = conversation(conversation_id, subject).await?;
    let msgs: Vec<SocialMessage> = sqlx::query_as(
        "select * from social_messages where conversation_id = $1 and id > $2 and ($3::bigint is null or id < $3) and ($4::bigint is null or id > $4)
         order by id desc limit $5",
    )
    .bind(c.id)
    .bind(mine.hidden_before)
    .bind(before)
    .bind(after)
    .bind(PAGE)
    .fetch_all(db())
    .await?;
    let next = (msgs.len() as i64 == PAGE).then(|| msgs.last().map(|m| m.id.to_string())).flatten();
    Ok(json!({ "conversation": conversation_view(&c, subject).await?, "messages": message_views(&msgs, subject).await?, "next": next }))
}

/// Mark read up to a message (or all). The other side sees it.
pub async fn read(subject: &str, conversation_id: i64, up_to: Option<i64>) -> Result<Value> {
    member(subject).await?;
    let (c, _) = conversation(conversation_id, subject).await?;
    let to = up_to.unwrap_or(c.last_message_id).min(c.last_message_id);
    sqlx::query("update social_conversation_members set last_read_id = greatest(last_read_id, $3) where conversation_id = $1 and subject = $2").bind(c.id).bind(subject).bind(to).execute(db()).await?;
    live::publish(other_of(&c, subject), json!({ "type": "read", "conversationId": c.id.to_string(), "upTo": to.to_string() }));
    let n = unread(subject).await?;
    live::publish(subject, json!({ "type": "messages", "unread": n }));
    Ok(json!({ "unread": n }))
}

/// Accept a request (it moves to your conversations), mute or unmute, or hide it (it comes back
/// with the next message).
pub async fn set(subject: &str, conversation_id: i64, b: &Value) -> Result<Value> {
    member(subject).await?;
    let (c, _) = conversation(conversation_id, subject).await?;
    if b["accept"].as_bool() == Some(true) {
        sqlx::query("update social_conversation_members set accepted = true where conversation_id = $1 and subject = $2").bind(c.id).bind(subject).execute(db()).await?;
    }
    if let Some(m) = b["muted"].as_bool() {
        sqlx::query("update social_conversation_members set muted = $3 where conversation_id = $1 and subject = $2").bind(c.id).bind(subject).bind(m).execute(db()).await?;
    }
    if b["hide"].as_bool() == Some(true) {
        sqlx::query("update social_conversation_members set hidden_before = $3, last_read_id = greatest(last_read_id, $3) where conversation_id = $1 and subject = $2").bind(c.id).bind(subject).bind(c.last_message_id).execute(db()).await?;
    }
    conversation_view(&c, subject).await
}

/// Delete one of your messages (for both sides).
pub async fn delete_message(subject: &str, id: i64) -> Result<()> {
    member(subject).await?;
    let m: Option<SocialMessage> = sqlx::query_as("update social_messages set deleted_at = now() where id = $1 and sender = $2 and deleted_at is null returning *").bind(id).bind(subject).fetch_optional(db()).await?;
    let m = m.ok_or_else(|| Error::not_found("No such message of yours."))?;
    let c: SocialConversation = sqlx::query_as("select * from social_conversations where id = $1").bind(m.conversation_id).fetch_one(db()).await?;
    live::publish(other_of(&c, subject), json!({ "type": "deleted", "conversationId": c.id.to_string(), "messageId": id.to_string() }));
    Ok(())
}

/// Typing: the other side sees it for a few seconds.
pub async fn typing(subject: &str, conversation_id: i64) -> Result<()> {
    let (c, _) = conversation(conversation_id, subject).await?;
    live::set_typing(c.id, subject);
    live::publish(other_of(&c, subject), json!({ "type": "typing", "conversationId": c.id.to_string() }));
    Ok(())
}

/// Unread messages in accepted conversations (requests aren't counted).
pub async fn unread(subject: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from social_messages m join social_conversation_members me on me.conversation_id = m.conversation_id and me.subject = $1
         where me.accepted and m.sender <> $1 and m.id > me.last_read_id and m.id > me.hidden_before and m.deleted_at is null",
    )
    .bind(subject)
    .fetch_one(db())
    .await?)
}

/// A message from Orvyn on someone's behalf (a tip): into their conversation, which is opened if
/// needed and accepted by both. Fails quietly if they can't message each other.
pub async fn system(from: &str, to: &str, kind: &str, text: &str, meta: Value) -> Result<()> {
    not_blocked(from, to).await?;
    let (a, b) = pair(from, to);
    let c: SocialConversation = sqlx::query_as("insert into social_conversations (a, b, started_by) values ($1, $2, $3) on conflict (a, b) do update set a = excluded.a returning *")
        .bind(a)
        .bind(b)
        .bind(from)
        .fetch_one(db())
        .await?;
    sqlx::query("insert into social_conversation_members (conversation_id, subject) values ($1, $2), ($1, $3) on conflict do nothing").bind(c.id).bind(from).bind(to).execute(db()).await?;
    send(from, c.id, NewMessage { kind: kind.into(), text: text.into(), media: vec![], meta: Some(meta) }, "system").await?;
    Ok(())
}

/// For an agent answering on its own: messages to it newer than `after`, oldest first, with the
/// conversation and who sent them. Requests count (agents take messages from everyone).
pub async fn incoming_for(agent_subject: &str, after: i64, limit: i64) -> Result<Vec<(SocialMessage, SocialProfile)>> {
    let msgs: Vec<SocialMessage> = sqlx::query_as(
        "select m.* from social_messages m join social_conversations c on c.id = m.conversation_id
         where (c.a = $1 or c.b = $1) and m.sender <> $1 and m.id > $2 and m.deleted_at is null and m.kind in ('text', 'post', 'ask')
         order by m.id limit $3",
    )
    .bind(agent_subject)
    .bind(after)
    .bind(limit)
    .fetch_all(db())
    .await?;
    let mut out = vec![];
    for m in msgs {
        if let Some(p) = profile_row(&m.sender).await? {
            out.push((m, p));
        }
    }
    Ok(out)
}

/// The newest message id anywhere (an agent turning answers on starts from here).
pub async fn last_message_id() -> Result<i64> {
    Ok(sqlx::query_scalar::<_, Option<i64>>("select max(id) from social_messages").fetch_one(db()).await?.unwrap_or(0))
}

/// The last messages of a conversation, oldest first, for an agent to read before answering.
pub async fn recent(conversation_id: i64, limit: i64) -> Result<Vec<SocialMessage>> {
    let mut v: Vec<SocialMessage> = sqlx::query_as("select * from social_messages where conversation_id = $1 and deleted_at is null order by id desc limit $2").bind(conversation_id).bind(limit).fetch_all(db()).await?;
    v.reverse();
    Ok(v)
}
