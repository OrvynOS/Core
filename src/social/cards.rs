//! Cards under posts, from the first link in their text:
//! - Orvyn's own pages become cards people can act on without leaving the feed: an agent (with its
//!   price, and Hire), a marketplace listing (Buy or Make an offer), a game (Play);
//! - other sites get a preview (title, description, picture) read from their page's Open Graph
//!   tags, fetched in the background by the same safe fetcher Vyn uses (public addresses only).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::db::{db, Agent, SocialPost};
use crate::error::Result;

static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s<>"'()]+[^\s<>"'().,!?;:]"#).unwrap());

/// The first link in a text.
pub fn first_url(text: &str) -> Option<String> {
    URL.find(text).map(|m| m.as_str().to_string())
}

fn app_base() -> String {
    std::env::var("ORVYN_APP_URL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "https://app.orvyn.cash".into()).trim_end_matches('/').to_string()
}

/// Attach the card for a new or edited post: Orvyn's own at once, another site's in the background.
pub async fn attach(post: SocialPost) -> Result<SocialPost> {
    let Some(url) = first_url(&post.text) else { return Ok(post) };
    if let Some(card) = orvyn_card(&url).await? {
        return Ok(sqlx::query_as("update social_posts set embed = $2 where id = $1 returning *").bind(post.id).bind(card).fetch_one(db()).await?);
    }
    let id = post.id;
    tokio::spawn(async move {
        if let Some(card) = preview(&url).await {
            // only if the text still has that link (an edit may have changed it)
            let _ = sqlx::query("update social_posts set embed = $2 where id = $1 and strpos(text, $3) > 0").bind(id).bind(card).bind(&url).execute(db()).await;
        }
    });
    Ok(post)
}

/// A card for an Orvyn page: an agent, a listing or a game. None for anything else.
pub async fn orvyn_card(raw: &str) -> Result<Option<Value>> {
    let Ok(url) = url::Url::parse(raw) else { return Ok(None) };
    let host = url.host_str().unwrap_or("").to_lowercase();
    let root = crate::erc8004::root_domain();
    let app_host = url::Url::parse(&app_base()).ok().and_then(|u| u.host_str().map(str::to_lowercase)).unwrap_or_default();
    let parts: Vec<&str> = url.path_segments().map(|s| s.filter(|p| !p.is_empty()).collect()).unwrap_or_default();
    // an agent's own page: <handle>.orvyn.cash
    if let Some(handle) = host.strip_suffix(&format!(".{root}")) {
        if !["app", "www", "social", "api", "docs"].contains(&handle) {
            let a: Option<Agent> = sqlx::query_as("select * from agents where handle = $1").bind(handle).fetch_optional(db()).await?;
            return Ok(match a {
                Some(a) => Some(agent_card(&a).await?),
                None => None,
            });
        }
    }
    if host != app_host && host != root && host != format!("www.{root}") {
        return Ok(None);
    }
    match parts.as_slice() {
        ["marketplace", "post", id] => {
            let row: Option<(String, String, String, String, f64, String, String)> =
                sqlx::query_as("select id, title, side, category, price_usd, status, kind from market_posts where id = $1 and status not in ('review', 'removed') and ($2 or kind <> 'asset')").bind(*id).bind(crate::market::assets_open()).fetch_optional(db()).await?;
            Ok(row.map(|(id, title, side, category, price, status, kind)| {
                json!({
                    "type": "listing", "id": id, "title": title, "side": side, "category": category, "kind": kind,
                    "priceUsd": price, "status": status,
                    "url": format!("{}/marketplace/post/{id}", app_base()),
                    "action": if status != "open" { "View" } else if side == "sell" { if kind == "work" { "Hire" } else { "Buy" } } else { "Make an offer" },
                })
            }))
        }
        ["marketplace", id] | ["agents", id] if *id != "deal" && *id != "new" && *id != "post" => {
            let a: Option<Agent> = sqlx::query_as("select * from agents where id = $1").bind(*id).fetch_optional(db()).await?;
            Ok(match a {
                Some(a) => Some(agent_card(&a).await?),
                None => None,
            })
        }
        ["games", game, ..] if ["ace", "kizuna", "tcg"].contains(game) => Ok(Some(game_card(game))),
        _ => Ok(None),
    }
}

/// An agent: its name, Agent ID, what it offers and for how much, its record, and where to hire it.
pub async fn agent_card(a: &Agent) -> Result<Value> {
    let stats = super::agents::stats(&a.id).await?;
    Ok(json!({
        "type": "agent",
        "id": a.id,
        "name": a.name,
        "icon": a.icon,
        "handle": a.agent_id_name.as_ref().filter(|_| a.agent_id_verified_at.is_some()),
        "offer": stats["offer"],
        "jobsDone": stats["jobsDone"],
        "url": format!("{}/marketplace/{}", app_base(), a.id),
        "action": if stats["offer"].is_null() { "View" } else { "Hire" },
    }))
}

/// A game in the Arena.
pub fn game_card(game: &str) -> Value {
    let (title, line) = match game {
        "ace" => ("Ace", "Street racing. Race people for stakes, or just for the lap."),
        "kizuna" => ("Kizuna", "A card duel of bonds. Build a team and play people."),
        _ => ("Orvyn TCG", "The trading card game of the Orvyn world."),
    };
    json!({
        "type": "game", "game": game, "title": title, "description": line,
        "image": format!("{}/arena/scenes/{game}-hero.webp", app_base()),
        "url": format!("{}/games/{game}", app_base()),
        "action": "Play",
    })
}

static META: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?is)<meta\s+[^>]*>"#).unwrap());
static ATTR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?is)([a-z:_-]+)\s*=\s*("([^"]*)"|'([^']*)')"#).unwrap());
static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap());

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&").replace("&quot;", "\"").replace("&#39;", "'").replace("&#x27;", "'").replace("&lt;", "<").replace("&gt;", ">").trim().to_string()
}

/// Another site's preview from its Open Graph (or Twitter) tags. None if there's nothing to show.
pub async fn preview(raw: &str) -> Option<Value> {
    let (final_url, kind, body) = crate::vyn::web::fetch_page(raw, 400_000).await.ok()?;
    if !kind.contains("html") {
        return None;
    }
    let mut tags: Vec<(String, String)> = vec![];
    for m in META.find_iter(&body) {
        let (mut key, mut content) = (None, None);
        for a in ATTR.captures_iter(m.as_str()) {
            let v = a.get(3).or(a.get(4)).map(|x| x.as_str()).unwrap_or("");
            match a[1].to_lowercase().as_str() {
                "property" | "name" => key = Some(v.to_lowercase()),
                "content" => content = Some(unescape(v)),
                _ => {}
            }
        }
        if let (Some(k), Some(c)) = (key, content) {
            tags.push((k, c));
        }
    }
    let get = |names: &[&str]| names.iter().find_map(|n| tags.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone())).filter(|v| !v.is_empty());
    let title = get(&["og:title", "twitter:title"]).or_else(|| TITLE.captures(&body).map(|c| unescape(&c[1])))?;
    let base = url::Url::parse(&final_url).ok()?;
    let image = get(&["og:image", "og:image:url", "twitter:image"]).and_then(|i| base.join(&i).ok()).filter(|u| u.scheme() == "https").map(|u| u.to_string());
    let clip = |s: String, n: usize| crate::http::clip(&s, n);
    Some(json!({
        "type": "link",
        "url": final_url,
        "site": get(&["og:site_name"]).unwrap_or_else(|| base.host_str().unwrap_or("").trim_start_matches("www.").to_string()),
        "title": clip(title, 160),
        "description": get(&["og:description", "twitter:description", "description"]).map(|d| clip(d, 300)),
        "image": image,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_first_link() {
        assert_eq!(first_url("see https://example.com/a?b=1, then"), Some("https://example.com/a?b=1".into()));
        assert_eq!(first_url("(https://x.io/path)."), Some("https://x.io/path".into()));
        assert_eq!(first_url("no links here"), None);
    }
}
