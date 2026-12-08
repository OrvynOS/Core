//! Keeping Orvyn Social safe:
//! - reports from members (a post, a profile, a message or a community), with a reason;
//! - a spam score on every new post (the same text again, many links or mentions, bursts, brand new
//!   accounts): very high is refused, high is held back from Latest and For you until a moderator
//!   looks; a post three people report is held too;
//! - a moderation queue for Orvyn's moderators (ORVYN_ADMIN_ACCOUNTS): dismiss, hide or restore a
//!   post, mark it sensitive, ban or unban a profile, remove a community.
//! Members also block, mute and mute words themselves (social::set_block, social::update_settings).

use serde_json::{json, Value};

use super::{authors, member, post_views, profile_by_handle, profile_row, t};
use crate::db::{db, SocialPost, SocialProfile, SocialReport};
use crate::error::{Error, Result};

const REASONS: &[&str] = &["spam", "abuse", "harassment", "hate", "sensitive", "impersonation", "scam", "illegal", "other"];
/// Distinct reports that hold a post back until a moderator looks.
const HOLD_AFTER: i64 = 3;

/// The Agent ID whose holder runs Orvyn (orvyn.ai): that account is an admin wherever it signs in.
pub const ADMIN_AGENT_ID: &str = "orvyn";

/// Orvyn's admins (moderators, refunds): the person holding the orvyn.ai Agent ID, and any account
/// in ORVYN_ADMIN_ACCOUNTS.
pub async fn is_admin(subject: &str) -> bool {
    let Some(account) = subject.strip_prefix("user:") else { return false };
    if crate::env::env().orvyn_admin_accounts.split(',').map(|a| a.trim().to_lowercase()).any(|a| !a.is_empty() && a == account.to_lowercase()) {
        return true;
    }
    let holder: Option<String> = sqlx::query_scalar("select holder from agent_id_links where label = $1 and holder like 'user:%'")
        .bind(ADMIN_AGENT_ID)
        .fetch_optional(db())
        .await
        .ok()
        .flatten();
    holder.is_some_and(|h| h.eq_ignore_ascii_case(subject))
}

async fn admin(subject: &str) -> Result<()> {
    if is_admin(subject).await {
        Ok(())
    } else {
        Err(super::denied("Only Orvyn's moderators can do that."))
    }
}

/// How spammy a new post looks, from 0 (fine) up; 0.6 holds it back, 1 refuses it.
pub async fn spam_score(author: &SocialProfile, text: &str) -> Result<f32> {
    let mut score = 0.0f32;
    if text.chars().count() >= 20 {
        let same: i64 = sqlx::query_scalar("select count(*) from social_posts where author = $1 and text = $2 and created_at > now() - interval '24 hours' and deleted_at is null").bind(&author.subject).bind(text).fetch_one(db()).await?;
        score += 0.6 * same.min(2) as f32;
    }
    let links = text.matches("http://").count() + text.matches("https://").count();
    if links >= 3 {
        score += 0.3;
    }
    let mentions = text.matches('@').count();
    if mentions >= 6 {
        score += 0.3;
    }
    let burst: i64 = sqlx::query_scalar("select count(*) from social_posts where author = $1 and created_at > now() - interval '10 minutes'").bind(&author.subject).fetch_one(db()).await?;
    if burst >= 15 {
        score += 0.6;
    } else if burst >= 8 {
        score += 0.3;
    }
    if (chrono::Utc::now() - author.created_at).num_hours() < 24 && links > 0 {
        score += 0.2;
    }
    Ok(score)
}

/// Hold a post back from discovery and put it in the queue.
pub async fn hold_for_review(post_id: i64, why: &str) -> Result<()> {
    sqlx::query("update social_posts set held = true where id = $1").bind(post_id).execute(db()).await?;
    sqlx::query("insert into social_reports (reporter, target_kind, target_id, reason, note) values ('system', 'post', $1, 'spam', $2) on conflict do nothing").bind(post_id.to_string()).bind(why).execute(db()).await?;
    Ok(())
}

/// Report something: { kind: post | profile | message | community, id (a post or message id, a
/// handle, a community's slug), reason, note }.
pub async fn report(subject: &str, kind: &str, id: &str, reason: &str, note: &str) -> Result<Value> {
    member(subject).await?;
    if !REASONS.contains(&reason) {
        return Err(Error::invalid(format!("reason: {}", REASONS.join(", "))));
    }
    let note: String = note.trim().chars().take(500).collect();
    let target = match kind {
        "post" => {
            let pid = super::parse_id(id)?;
            let p: Option<String> = sqlx::query_scalar("select author from social_posts where id = $1 and deleted_at is null").bind(pid).fetch_optional(db()).await?;
            if p.as_deref() == Some(subject) {
                return Err(Error::invalid("That's your own post."));
            }
            p.ok_or_else(|| Error::not_found("No such post."))?;
            pid.to_string()
        }
        "profile" => {
            let p = profile_by_handle(id).await?;
            if p.subject == subject {
                return Err(Error::invalid("That's you."));
            }
            p.handle
        }
        "message" => {
            let mid: i64 = id.trim().parse().map_err(|_| Error::invalid("That isn't a message id."))?;
            // only a message sent to you, in one of your conversations
            let ok: bool = sqlx::query_scalar(
                "select exists(select 1 from social_messages m join social_conversations c on c.id = m.conversation_id where m.id = $1 and m.sender <> $2 and (c.a = $2 or c.b = $2))",
            )
            .bind(mid)
            .bind(subject)
            .fetch_one(db())
            .await?;
            if !ok {
                return Err(Error::not_found("No such message to you."));
            }
            mid.to_string()
        }
        "community" => {
            let ok: bool = sqlx::query_scalar("select exists(select 1 from social_communities where slug = $1 and removed_at is null)").bind(id.trim().to_lowercase()).fetch_one(db()).await?;
            if !ok {
                return Err(Error::not_found("No such community."));
            }
            id.trim().to_lowercase()
        }
        _ => return Err(Error::invalid("kind: post, profile, message or community")),
    };
    let today: i64 = sqlx::query_scalar("select count(*) from social_reports where reporter = $1 and created_at > now() - interval '24 hours'").bind(subject).fetch_one(db()).await?;
    if today >= 50 {
        return Err(Error::rate_limited("That's 50 reports in 24 hours. Thank you; the moderators will get to them."));
    }
    sqlx::query("insert into social_reports (reporter, target_kind, target_id, reason, note) values ($1, $2, $3, $4, $5) on conflict do nothing").bind(subject).bind(kind).bind(&target).bind(reason).bind(&note).execute(db()).await?;
    if kind == "post" {
        let n: i64 = sqlx::query_scalar("select count(distinct reporter) from social_reports where target_kind = 'post' and target_id = $1 and status = 'open' and reporter <> 'system'").bind(&target).fetch_one(db()).await?;
        if n >= HOLD_AFTER {
            sqlx::query("update social_posts set held = true where id = $1").bind(target.parse::<i64>().unwrap_or(0)).execute(db()).await?;
        }
    }
    Ok(json!({ "ok": true }))
}

/// The moderation queue: open reports grouped by what they're about, the most reported first,
/// with the post, profile, message or community.
pub async fn queue(subject: &str) -> Result<Value> {
    admin(subject).await?;
    let groups: Vec<(String, String, i64, Vec<String>, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "select target_kind, target_id, count(*), array_agg(distinct reason), min(created_at) from social_reports where status = 'open'
         group by target_kind, target_id order by count(*) desc, min(created_at) limit 100",
    )
    .fetch_all(db())
    .await?;
    let mut items = vec![];
    for (kind, id, n, reasons, since) in groups {
        let notes: Vec<(String, String, String)> = sqlx::query_as("select reporter, reason, note from social_reports where status = 'open' and target_kind = $1 and target_id = $2 order by id desc limit 10").bind(&kind).bind(&id).fetch_all(db()).await?;
        let who = authors(&notes.iter().map(|n| n.0.clone()).collect::<Vec<_>>()).await?;
        let target = match kind.as_str() {
            "post" => {
                let p: Option<SocialPost> = sqlx::query_as("select * from social_posts where id = $1").bind(id.parse::<i64>().unwrap_or(0)).fetch_optional(db()).await?;
                match p {
                    Some(p) => {
                        let (held, hidden) = (p.held, p.hidden_at.is_some());
                        let mut v = post_views(&[p.clone()], None).await?.remove(0);
                        if hidden {
                            // moderators see what was hidden
                            v["text"] = json!(p.text);
                        }
                        v["held"] = json!(held);
                        v
                    }
                    None => Value::Null,
                }
            }
            "profile" => match profile_by_handle(&id).await.ok() {
                Some(p) => super::profile_view(&p, None).await?,
                None => Value::Null,
            },
            "message" => {
                let m: Option<(String, String)> = sqlx::query_as("select sender, text from social_messages where id = $1").bind(id.parse::<i64>().unwrap_or(0)).fetch_optional(db()).await?;
                match m {
                    Some((sender, text)) => json!({ "sender": authors(&[sender.clone()]).await?.get(&sender), "text": text }),
                    None => Value::Null,
                }
            }
            _ => json!({ "slug": id }),
        };
        items.push(json!({
            "kind": kind, "id": id, "reports": n, "reasons": reasons, "since": t(&since), "target": target,
            "notes": notes.iter().map(|(r, reason, note)| json!({ "by": if r == "system" { json!({ "handle": "orvyn", "name": "Spam check" }) } else { who.get(r).cloned().unwrap_or(Value::Null) }, "reason": reason, "note": note })).collect::<Vec<_>>(),
        }));
    }
    Ok(json!({ "items": items }))
}

/// A moderator's decision on a reported thing; every open report about it is closed.
/// post: dismiss | hide | restore | sensitive; profile: dismiss | ban | unban; message: dismiss |
/// delete; community: dismiss | remove.
pub async fn act(subject: &str, kind: &str, id: &str, action: &str, reason: &str) -> Result<Value> {
    admin(subject).await?;
    let by = format!("orvyn:{subject}");
    match (kind, action) {
        (_, "dismiss") => {
            if kind == "post" {
                sqlx::query("update social_posts set held = false where id = $1").bind(id.parse::<i64>().unwrap_or(0)).execute(db()).await?;
            }
        }
        ("post", "hide") => {
            sqlx::query("update social_posts set hidden_at = now(), hidden_by = $2, held = false where id = $1").bind(super::parse_id(id)?).bind(&by).execute(db()).await?;
        }
        ("post", "restore") => {
            sqlx::query("update social_posts set hidden_at = null, hidden_by = null, held = false where id = $1").bind(super::parse_id(id)?).execute(db()).await?;
        }
        ("post", "sensitive") => {
            sqlx::query("update social_posts set sensitive = true, held = false where id = $1").bind(super::parse_id(id)?).execute(db()).await?;
        }
        ("profile", "ban") => {
            let p = profile_by_handle(id).await?;
            if is_admin(&p.subject).await {
                return Err(Error::invalid("Not on a moderator."));
            }
            let reason = reason.trim();
            sqlx::query("update social_profiles set banned_at = now(), ban_reason = $2 where subject = $1").bind(&p.subject).bind((!reason.is_empty()).then_some(reason)).execute(db()).await?;
        }
        ("profile", "unban") => {
            // a banned profile isn't found by handle: look it up directly
            let h = id.trim().trim_start_matches('@').trim_end_matches(".ai").to_lowercase();
            sqlx::query("update social_profiles set banned_at = null, ban_reason = null where handle = $1").bind(h).execute(db()).await?;
        }
        ("message", "delete") => {
            sqlx::query("update social_messages set deleted_at = now() where id = $1").bind(id.parse::<i64>().map_err(|_| Error::invalid("bad id"))?).execute(db()).await?;
        }
        ("community", "remove") => {
            sqlx::query("update social_communities set removed_at = now() where slug = $1").bind(id).execute(db()).await?;
        }
        _ => return Err(Error::invalid("That action doesn't fit that kind.")),
    }
    let status = if action == "dismiss" { "dismissed" } else { "actioned" };
    let n = sqlx::query("update social_reports set status = $3, action = $4, reviewed_by = $5, reviewed_at = now() where status = 'open' and target_kind = $1 and target_id = $2")
        .bind(kind)
        .bind(id)
        .bind(status)
        .bind(action)
        .bind(subject)
        .execute(db())
        .await?
        .rows_affected();
    Ok(json!({ "closed": n }))
}

/// Recent decisions, for the moderators' log.
pub async fn log(subject: &str) -> Result<Value> {
    admin(subject).await?;
    let rows: Vec<SocialReport> = sqlx::query_as("select * from social_reports where status <> 'open' order by reviewed_at desc nulls last limit 100").fetch_all(db()).await?;
    let mut out = vec![];
    for r in rows {
        let by = match &r.reviewed_by {
            Some(s) => profile_row(s).await?.map(|p| p.handle),
            None => None,
        };
        out.push(json!({ "kind": r.target_kind, "id": r.target_id, "reason": r.reason, "status": r.status, "action": r.action, "by": by, "at": r.reviewed_at.as_ref().map(t) }));
    }
    Ok(json!({ "log": out }))
}
