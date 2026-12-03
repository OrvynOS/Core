//! Drafts and scheduled posts. A draft is a post's body kept for later (on every device); give it
//! a time and it's posted then, by the background loop here (`start_background`). A scheduled post
//! that can't be posted (deleted media, a community left, a limit reached) keeps the reason.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::{member, t, NewPost};
use crate::db::{db, SocialDraft};
use crate::error::{Error, Result};

const DRAFTS_MAX: i64 = 100;
const SCHEDULE_MAX_DAYS: i64 = 30;

fn view(d: &SocialDraft) -> Value {
    json!({
        "id": d.id.to_string(),
        "body": d.body,
        "publishAt": d.publish_at.as_ref().map(t),
        "postId": d.post_id.map(|p| p.to_string()),
        "error": d.error,
        "updatedAt": t(&d.updated_at),
    })
}

fn check_time(at: Option<&str>) -> Result<Option<DateTime<Utc>>> {
    let Some(at) = at.filter(|a| !a.is_empty()) else { return Ok(None) };
    let at = DateTime::parse_from_rfc3339(at).map_err(|_| Error::invalid("publishAt: a time like 2026-12-04T09:00:00Z"))?.with_timezone(&Utc);
    let now = Utc::now();
    if at < now + chrono::Duration::minutes(1) || at > now + chrono::Duration::days(SCHEDULE_MAX_DAYS) {
        return Err(Error::invalid(format!("Schedule a post from a minute to {SCHEDULE_MAX_DAYS} days ahead.")));
    }
    Ok(Some(at))
}

/// Save a draft (new, or `id` to change it): { body: { text, media, poll, community, sensitive,
/// replyTo, quoteOf }, publishAt? }. A time makes it a scheduled post.
pub async fn save(subject: &str, id: Option<i64>, b: &Value) -> Result<Value> {
    member(subject).await?;
    let body = b["body"].clone();
    let n = NewPost::from_json(&body)?;
    if n.text.chars().count() > super::POST_MAX_CHARS {
        return Err(Error::invalid(format!("Posts are up to {} characters.", super::POST_MAX_CHARS)));
    }
    let at = check_time(b["publishAt"].as_str())?;
    if at.is_some() && n.text.trim().is_empty() && n.media.is_empty() {
        return Err(Error::invalid("Write something to schedule."));
    }
    let d: SocialDraft = match id {
        Some(id) => sqlx::query_as("update social_drafts set body = $3, publish_at = $4, error = null, updated_at = now() where id = $1 and author = $2 and post_id is null returning *")
            .bind(id)
            .bind(subject)
            .bind(&body)
            .bind(at)
            .fetch_optional(db())
            .await?
            .ok_or_else(|| Error::not_found("No such draft."))?,
        None => {
            let n: i64 = sqlx::query_scalar("select count(*) from social_drafts where author = $1 and post_id is null").bind(subject).fetch_one(db()).await?;
            if n >= DRAFTS_MAX {
                return Err(Error::rate_limited(format!("You have {DRAFTS_MAX} drafts, the limit. Post or delete some.")));
            }
            sqlx::query_as("insert into social_drafts (author, body, publish_at) values ($1, $2, $3) returning *").bind(subject).bind(&body).bind(at).fetch_one(db()).await?
        }
    };
    Ok(view(&d))
}

/// Your drafts and scheduled posts (not yet posted), scheduled first by time, then drafts.
pub async fn list(subject: &str) -> Result<Value> {
    member(subject).await?;
    let rows: Vec<SocialDraft> = sqlx::query_as("select * from social_drafts where author = $1 and post_id is null order by publish_at nulls last, updated_at desc limit 100").bind(subject).fetch_all(db()).await?;
    Ok(json!({ "drafts": rows.iter().map(view).collect::<Vec<_>>() }))
}

pub async fn delete(subject: &str, id: i64) -> Result<()> {
    member(subject).await?;
    let n = sqlx::query("delete from social_drafts where id = $1 and author = $2 and post_id is null").bind(id).bind(subject).execute(db()).await?.rows_affected();
    if n == 0 {
        return Err(Error::not_found("No such draft."));
    }
    Ok(())
}

/// Post a draft now.
pub async fn publish(subject: &str, id: i64, via: &str) -> Result<Value> {
    let d: SocialDraft = sqlx::query_as("select * from social_drafts where id = $1 and author = $2 and post_id is null").bind(id).bind(subject).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such draft."))?;
    let post = super::create(subject, NewPost::from_json(&d.body)?, via).await?;
    let pid: i64 = post["id"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
    sqlx::query("update social_drafts set post_id = $2, updated_at = now() where id = $1").bind(id).bind(pid).execute(db()).await?;
    Ok(post)
}

/// Post what's due.
async fn sweep() -> Result<usize> {
    let due: Vec<SocialDraft> = sqlx::query_as("select * from social_drafts where post_id is null and error is null and publish_at <= now() order by publish_at limit 50").fetch_all(db()).await?;
    let n = due.len();
    for d in due {
        // claim it, so two servers never post it twice
        let claimed = sqlx::query("update social_drafts set error = '' where id = $1 and error is null and post_id is null").bind(d.id).execute(db()).await?.rows_affected();
        if claimed == 0 {
            continue;
        }
        let r = async { super::create(&d.author, NewPost::from_json(&d.body)?, "scheduled").await }.await;
        match r {
            Ok(post) => {
                let pid: i64 = post["id"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
                sqlx::query("update social_drafts set post_id = $2, error = null, updated_at = now() where id = $1").bind(d.id).bind(pid).execute(db()).await?;
            }
            Err(e) => {
                sqlx::query("update social_drafts set error = $2, updated_at = now() where id = $1").bind(d.id).bind(&e.message).execute(db()).await?;
            }
        }
    }
    Ok(n)
}

/// Scheduled posts, every 20 seconds. Once per process.
pub fn start_background() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tokio::spawn(async {
            let mut t = tokio::time::interval(std::time::Duration::from_secs(20));
            loop {
                t.tick().await;
                if let Err(e) = sweep().await {
                    eprintln!("[social] scheduled posts: {}", e.message);
                }
            }
        });
    });
}

/// For tests: post what's due now.
pub async fn run_due() -> Result<usize> {
    sweep().await
}
