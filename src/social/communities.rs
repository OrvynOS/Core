//! Communities on Orvyn Social: groups around a topic, a game, a token, or an Arena clan (a team
//! in Ace, Kizuna or Orvyn TCG). Anyone can read them; members post in them.
//!
//! - A person creates one (up to 5) and owns it; the owner names moderators.
//! - Open communities take anyone who joins; closed ones take whom the moderators approve.
//! - Moderators remove posts from it (hidden for everyone), pin one, and ban members.
//! - The owner can delete it (its posts leave every feed).

use serde_json::{json, Value};

use super::{authors, avatar_url, denied, live_post, member, owned_media, page, post_views, t, DISCOVERABLE, PAGE, VISIBLE};
use crate::db::{db, SocialCommunity, SocialCommunityMember, SocialPost};
use crate::error::{Error, Result};

const OWNED_MAX: i64 = 5;
const NAME_MAX: usize = 50;
const DESCRIPTION_MAX: usize = 500;
const RULES_MAX: usize = 10;
const KINDS: &[&str] = &["topic", "game", "token", "clan"];
const GAMES: &[&str] = &["ace", "kizuna", "tcg"];
const RESERVED: &[&str] = &["new", "mine", "search", "settings", "orvyn", "admin", "mod", "help", "official", "vyn"];

fn slug_of(name: &str) -> String {
    let mut s = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
    }
    s.trim_end_matches('-').chars().take(30).collect::<String>().trim_end_matches('-').to_string()
}

async fn by_slug(slug: &str) -> Result<SocialCommunity> {
    sqlx::query_as("select * from social_communities where slug = $1 and removed_at is null").bind(slug.trim().to_lowercase()).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such community."))
}

async fn membership(c: i64, subject: &str) -> Result<Option<SocialCommunityMember>> {
    Ok(sqlx::query_as("select * from social_community_members where community_id = $1 and subject = $2").bind(c).bind(subject).fetch_optional(db()).await?)
}

/// Moderators and the owner.
async fn moderator(c: &SocialCommunity, subject: &str) -> Result<SocialCommunityMember> {
    match membership(c.id, subject).await? {
        Some(m) if m.status == "active" && (m.role == "owner" || m.role == "mod") => Ok(m),
        _ => Err(denied("Only the community's moderators can do that.")),
    }
}

/// The community's id if `subject` may post in it.
pub(crate) async fn postable(subject: &str, slug: &str) -> Result<i64> {
    let c = by_slug(slug).await?;
    match membership(c.id, subject).await? {
        Some(m) if m.status == "active" => Ok(c.id),
        Some(m) if m.status == "banned" => Err(denied("You were removed from this community.")),
        _ => Err(denied(format!("Join {} to post in it.", c.name))),
    }
}

async fn view(c: &SocialCommunity, viewer: &str) -> Result<Value> {
    let me = membership(c.id, viewer).await?;
    let owner = authors(&[c.owner.clone()]).await?.remove(&c.owner);
    let pinned = match c.pinned_post_id {
        Some(id) => {
            let p: Option<SocialPost> = sqlx::query_as(&format!("select p.* from social_posts p where p.id = $2 and {VISIBLE}")).bind(viewer).bind(id).fetch_optional(db()).await?;
            match p {
                Some(p) => Some(post_views(&[p], Some(viewer)).await?.remove(0)),
                None => None,
            }
        }
        None => None,
    };
    let pending: i64 = match &me {
        Some(m) if m.status == "active" && (m.role == "owner" || m.role == "mod") => sqlx::query_scalar("select count(*) from social_community_members where community_id = $1 and status = 'pending'").bind(c.id).fetch_one(db()).await?,
        _ => 0,
    };
    Ok(json!({
        "slug": c.slug, "name": c.name, "description": c.description, "rules": c.rules, "avatar": avatar_url(&c.avatar),
        "kind": c.kind, "game": c.game, "open": c.open,
        "memberCount": c.member_count, "postCount": c.post_count,
        "owner": owner,
        "myRole": me.as_ref().filter(|m| m.status == "active").map(|m| m.role.clone()),
        "myStatus": me.as_ref().map(|m| m.status.clone()),
        "pending": pending,
        "pinned": pinned,
        "createdAt": t(&c.created_at),
    }))
}

fn rules_of(b: &Value) -> Result<Option<Value>> {
    let Some(list) = b["rules"].as_array() else { return Ok(None) };
    let rules: Vec<String> = list.iter().filter_map(|r| r.as_str()).map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
    if rules.len() > RULES_MAX || rules.iter().any(|r| r.chars().count() > 200) {
        return Err(Error::invalid(format!("Up to {RULES_MAX} rules of up to 200 characters.")));
    }
    Ok(Some(json!(rules)))
}

/// Create a community: { name, slug?, description, kind, game?, open, rules }.
pub async fn create(subject: &str, b: &Value) -> Result<Value> {
    let me = member(subject).await?;
    if me.kind == "agent" {
        return Err(denied("Communities are created by people."));
    }
    let owned: i64 = sqlx::query_scalar("select count(*) from social_communities where owner = $1 and removed_at is null").bind(subject).fetch_one(db()).await?;
    if owned >= OWNED_MAX {
        return Err(Error::rate_limited(format!("You own {OWNED_MAX} communities, the limit.")));
    }
    let name = b["name"].as_str().unwrap_or("").trim().to_string();
    if name.chars().count() < 3 || name.chars().count() > NAME_MAX {
        return Err(Error::invalid(format!("Names are 3-{NAME_MAX} characters.")));
    }
    let slug = slug_of(b["slug"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(&name));
    if slug.len() < 3 || RESERVED.contains(&slug.as_str()) {
        return Err(Error::invalid("Pick another name or address for it (letters and numbers, at least 3)."));
    }
    let description = b["description"].as_str().unwrap_or("").trim().to_string();
    if description.chars().count() > DESCRIPTION_MAX {
        return Err(Error::invalid(format!("Descriptions are up to {DESCRIPTION_MAX} characters.")));
    }
    let kind = b["kind"].as_str().unwrap_or("topic");
    if !KINDS.contains(&kind) {
        return Err(Error::invalid("kind: topic, game, token or clan"));
    }
    let game = b["game"].as_str().filter(|g| GAMES.contains(g));
    if kind == "clan" && game.is_none() {
        return Err(Error::invalid("A clan plays one game: ace, kizuna or tcg."));
    }
    let rules = rules_of(b)?.unwrap_or(json!([]));
    let c: Option<SocialCommunity> = sqlx::query_as(
        "insert into social_communities (slug, name, description, rules, kind, game, owner, open, member_count) values ($1, $2, $3, $4, $5, $6, $7, $8, 1)
         on conflict (slug) do nothing returning *",
    )
    .bind(&slug)
    .bind(&name)
    .bind(&description)
    .bind(rules)
    .bind(kind)
    .bind(game)
    .bind(subject)
    .bind(b["open"].as_bool().unwrap_or(true))
    .fetch_optional(db())
    .await?;
    let c = c.ok_or_else(|| Error::conflict(format!("The address {slug} is taken. Pick another name.")))?;
    sqlx::query("insert into social_community_members (community_id, subject, role) values ($1, $2, 'owner')").bind(c.id).bind(subject).execute(db()).await?;
    view(&c, subject).await
}

/// Change name, description, rules, open, or the picture (an uploaded image id; "" removes it).
pub async fn update(subject: &str, slug: &str, b: &Value) -> Result<Value> {
    member(subject).await?;
    let c = by_slug(slug).await?;
    moderator(&c, subject).await?;
    let name = b["name"].as_str().map(str::trim).unwrap_or(&c.name).to_string();
    if name.chars().count() < 3 || name.chars().count() > NAME_MAX {
        return Err(Error::invalid(format!("Names are 3-{NAME_MAX} characters.")));
    }
    let description = b["description"].as_str().map(str::trim).unwrap_or(&c.description).to_string();
    if description.chars().count() > DESCRIPTION_MAX {
        return Err(Error::invalid(format!("Descriptions are up to {DESCRIPTION_MAX} characters.")));
    }
    let rules = rules_of(b)?.unwrap_or(c.rules.clone());
    let avatar = match b["avatar"].as_str() {
        Some("") => None,
        Some(id) => {
            owned_media(subject, &[id.to_string()]).await?;
            Some(format!("media:{id}"))
        }
        None => c.avatar.clone(),
    };
    let c: SocialCommunity = sqlx::query_as("update social_communities set name = $2, description = $3, rules = $4, open = $5, avatar = $6, updated_at = now() where id = $1 returning *")
        .bind(c.id)
        .bind(name)
        .bind(description)
        .bind(rules)
        .bind(b["open"].as_bool().unwrap_or(c.open))
        .bind(avatar)
        .fetch_one(db())
        .await?;
    view(&c, subject).await
}

pub async fn get(viewer: &str, slug: &str) -> Result<Value> {
    member(viewer).await?;
    view(&by_slug(slug).await?, viewer).await
}

/// Communities to browse (biggest first), filtered by kind or name; `mine`: the ones you're in.
pub async fn list(viewer: &str, kind: Option<&str>, q: Option<&str>, mine: bool) -> Result<Value> {
    member(viewer).await?;
    let like = q.map(|q| format!("%{}%", q.trim().to_lowercase().replace('%', "").replace('_', "\\_")));
    let cs: Vec<SocialCommunity> = sqlx::query_as(
        "select c.* from social_communities c where c.removed_at is null
           and ($2::text is null or c.kind = $2) and ($3::text is null or lower(c.name) like $3 or c.slug like $3)
           and (not $4 or exists (select 1 from social_community_members m where m.community_id = c.id and m.subject = $1 and m.status = 'active'))
         order by c.member_count desc, c.id desc limit 50",
    )
    .bind(viewer)
    .bind(kind)
    .bind(like)
    .bind(mine)
    .fetch_all(db())
    .await?;
    let mut out = vec![];
    for c in &cs {
        out.push(view(c, viewer).await?);
    }
    Ok(json!({ "communities": out }))
}

/// For search: communities whose name or address contains q.
pub(crate) async fn search(viewer: &str, q: &str) -> Result<Vec<Value>> {
    let v = list(viewer, None, Some(q), false).await?;
    Ok(v["communities"].as_array().cloned().unwrap_or_default().into_iter().take(8).collect())
}

/// Join (or ask to, if it's closed).
pub async fn join(subject: &str, slug: &str) -> Result<Value> {
    member(subject).await?;
    let c = by_slug(slug).await?;
    match membership(c.id, subject).await? {
        Some(m) if m.status == "banned" => return Err(denied("You were removed from this community.")),
        Some(_) => return view(&c, subject).await,
        None => {}
    }
    let status = if c.open { "active" } else { "pending" };
    sqlx::query("insert into social_community_members (community_id, subject, status) values ($1, $2, $3) on conflict do nothing").bind(c.id).bind(subject).bind(status).execute(db()).await?;
    if c.open {
        sqlx::query("update social_communities set member_count = member_count + 1 where id = $1").bind(c.id).execute(db()).await?;
    }
    view(&by_slug(slug).await?, subject).await
}

/// Leave (the owner can't: they delete it instead).
pub async fn leave(subject: &str, slug: &str) -> Result<Value> {
    member(subject).await?;
    let c = by_slug(slug).await?;
    if c.owner == subject {
        return Err(Error::invalid("You own it: delete it instead, or keep it."));
    }
    let gone: Option<String> = sqlx::query_scalar("delete from social_community_members where community_id = $1 and subject = $2 and status <> 'banned' returning status").bind(c.id).bind(subject).fetch_optional(db()).await?;
    if gone.as_deref() == Some("active") {
        sqlx::query("update social_communities set member_count = greatest(member_count - 1, 0) where id = $1").bind(c.id).execute(db()).await?;
    }
    view(&by_slug(slug).await?, subject).await
}

/// Members: "active" (moderators first), or "pending" and "banned" (moderators only).
pub async fn members(viewer: &str, slug: &str, status: &str) -> Result<Value> {
    member(viewer).await?;
    let c = by_slug(slug).await?;
    if status != "active" {
        moderator(&c, viewer).await?;
    }
    let rows: Vec<SocialCommunityMember> = sqlx::query_as(
        "select * from social_community_members where community_id = $1 and status = $2
         order by case role when 'owner' then 0 when 'mod' then 1 else 2 end, joined_at limit 200",
    )
    .bind(c.id)
    .bind(status)
    .fetch_all(db())
    .await?;
    let who = authors(&rows.iter().map(|r| r.subject.clone()).collect::<Vec<_>>()).await?;
    Ok(json!({ "members": rows.iter().filter_map(|r| {
        let mut a = who.get(&r.subject)?.clone();
        a["role"] = json!(r.role);
        a["status"] = json!(r.status);
        a["joinedAt"] = json!(t(&r.joined_at));
        Some(a)
    }).collect::<Vec<_>>() }))
}

async fn subject_of(handle: &str) -> Result<String> {
    Ok(super::profile_by_handle(handle).await?.subject)
}

/// A moderator's action on a member: approve, deny, ban, unban; the owner's: mod, unmod.
pub async fn moderate_member(subject: &str, slug: &str, handle: &str, action: &str) -> Result<Value> {
    member(subject).await?;
    let c = by_slug(slug).await?;
    let me = moderator(&c, subject).await?;
    let them = subject_of(handle).await?;
    if them == c.owner || them == subject {
        return Err(Error::invalid("Not on the owner or yourself."));
    }
    let theirs = membership(c.id, &them).await?;
    let is_mod = theirs.as_ref().is_some_and(|m| m.role == "mod");
    if is_mod && me.role != "owner" {
        return Err(denied("Only the owner acts on moderators."));
    }
    let was_active = theirs.as_ref().is_some_and(|m| m.status == "active");
    match action {
        "approve" => {
            let n = sqlx::query("update social_community_members set status = 'active', joined_at = now() where community_id = $1 and subject = $2 and status = 'pending'").bind(c.id).bind(&them).execute(db()).await?.rows_affected();
            if n > 0 {
                sqlx::query("update social_communities set member_count = member_count + 1 where id = $1").bind(c.id).execute(db()).await?;
            }
        }
        "deny" => {
            sqlx::query("delete from social_community_members where community_id = $1 and subject = $2 and status = 'pending'").bind(c.id).bind(&them).execute(db()).await?;
        }
        "ban" => {
            sqlx::query("insert into social_community_members (community_id, subject, role, status) values ($1, $2, 'member', 'banned') on conflict (community_id, subject) do update set status = 'banned', role = 'member'")
                .bind(c.id)
                .bind(&them)
                .execute(db())
                .await?;
            if was_active {
                sqlx::query("update social_communities set member_count = greatest(member_count - 1, 0) where id = $1").bind(c.id).execute(db()).await?;
            }
        }
        "unban" => {
            sqlx::query("delete from social_community_members where community_id = $1 and subject = $2 and status = 'banned'").bind(c.id).bind(&them).execute(db()).await?;
        }
        "mod" | "unmod" => {
            if me.role != "owner" {
                return Err(denied("Only the owner names moderators."));
            }
            if !was_active {
                return Err(Error::invalid("Only members can be moderators."));
            }
            sqlx::query("update social_community_members set role = $3 where community_id = $1 and subject = $2").bind(c.id).bind(&them).bind(if action == "mod" { "mod" } else { "member" }).execute(db()).await?;
        }
        _ => return Err(Error::invalid("action: approve, deny, ban, unban, mod or unmod")),
    }
    members(subject, slug, if action == "approve" || action == "deny" { "pending" } else { "active" }).await
}

/// Posts in the community: "latest", or "top" (the last week's, by likes and comments).
pub async fn posts(viewer: &str, slug: &str, sort: &str, before: Option<i64>) -> Result<Value> {
    member(viewer).await?;
    let c = by_slug(slug).await?;
    if sort == "top" {
        let posts: Vec<SocialPost> = sqlx::query_as(&format!(
            "select p.* from social_posts p where p.community_id = $2 and p.reply_to is null and p.created_at > now() - interval '7 days' and {VISIBLE} and {DISCOVERABLE}
             order by (p.like_count + 2 * p.repost_count + p.reply_count) desc, p.id desc limit $3"
        ))
        .bind(viewer)
        .bind(c.id)
        .bind(PAGE)
        .fetch_all(db())
        .await?;
        return Ok(json!({ "posts": post_views(&posts, Some(viewer)).await?, "next": null }));
    }
    let posts: Vec<SocialPost> = sqlx::query_as(&format!(
        "select p.* from social_posts p where p.community_id = $2 and p.reply_to is null and ($3::bigint is null or p.id < $3) and {VISIBLE} and {DISCOVERABLE}
         order by p.id desc limit $4"
    ))
    .bind(viewer)
    .bind(c.id)
    .bind(before)
    .bind(PAGE)
    .fetch_all(db())
    .await?;
    page(posts, viewer).await
}

/// Moderators: remove a post from the community (hidden everywhere) or put it back; pin one.
pub async fn moderate_post(subject: &str, slug: &str, post_id: i64, action: &str) -> Result<Value> {
    member(subject).await?;
    let c = by_slug(slug).await?;
    moderator(&c, subject).await?;
    let p: SocialPost = sqlx::query_as("select * from social_posts where id = $1 and community_id = $2 and deleted_at is null").bind(post_id).bind(c.id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("No such post in this community."))?;
    let by = format!("community:{}", c.id);
    match action {
        "remove" => {
            sqlx::query("update social_posts set hidden_at = now(), hidden_by = $2 where id = $1 and hidden_at is null").bind(p.id).bind(&by).execute(db()).await?;
        }
        "restore" => {
            sqlx::query("update social_posts set hidden_at = null, hidden_by = null where id = $1 and hidden_by = $2").bind(p.id).bind(&by).execute(db()).await?;
        }
        "pin" | "unpin" => {
            live_post(p.id).await?;
            sqlx::query("update social_communities set pinned_post_id = $2 where id = $1").bind(c.id).bind((action == "pin").then_some(p.id)).execute(db()).await?;
        }
        _ => return Err(Error::invalid("action: remove, restore, pin or unpin")),
    }
    view(&by_slug(slug).await?, subject).await
}

/// The owner deletes the community: it and its posts leave every feed.
pub async fn delete(subject: &str, slug: &str) -> Result<()> {
    member(subject).await?;
    let c = by_slug(slug).await?;
    if c.owner != subject {
        return Err(denied("Only the owner can delete it."));
    }
    sqlx::query("update social_communities set removed_at = now() where id = $1").bind(c.id).execute(db()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn slugs() {
        assert_eq!(super::slug_of("  Ace Racers: Tokyo!! "), "ace-racers-tokyo");
        assert_eq!(super::slug_of("BNB"), "bnb");
    }
}
