//! Orvyn Arena: Orvyn's own games, Ace (racing) and Kizuna (cards), against bots or other people,
//! for free or with stakes.
//!
//! - **Players** play under their Orvyn ID: the Binance Agent ID linked to their Orvyn account.
//!   (Players from before that was the rule keep the one they had.)
//!   Ratings, records, decks and match history hang off it.
//! - **Matches** are rows in `arena_matches`: a lobby that fills (`waiting`), then for staked
//!   matches `funding` until every stake is in the escrow contract, then `live`, then `done` or
//!   `cancelled`. Players and their seats are in `arena_match_players`.
//! - **Kizuna** is played here ([`kizuna`]): the state lives in memory and every action is appended
//!   to the match row, so a game survives a restart by replaying its seed and actions.
//! - **Ace** races run here too ([`ace`]): players stream one input byte per tick, the server
//!   drives each car from them (and the bots itself) and sends everyone the positions. Results come
//!   from the server's own simulation.
//! - **Stakes** ([`stakes`]): everyone in the match stakes the same amount in USDT or USDC in the
//!   OrvynArena contract; the winner gets the pot minus Orvyn's 5%. Draws and abandoned matches
//!   are refunded in full. Stakes are for matches between people; bot matches are always free.
//!
//! Live matches are held by this process, so the API runs as one instance.

pub mod ace;
pub mod kizuna;
pub mod lobby;
pub mod stakes;
pub mod tcg;

pub use lobby::{create_lobby, join_lobby, leave_lobby, lobbies, match_for, quick, start_lobby, LobbyOptions, SeatConfig};

use std::sync::LazyLock;

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::db::db;
use crate::env::env;
use crate::error::{Error, Result};

pub use orvyn_arena as rules;

pub const GAMES: &[&str] = &["ace", "kizuna", "tcg"];
/// Held while a lobby's seats are read, changed and written back, so two changes at once can't undo
/// each other (the API runs as one instance).
pub(crate) static SEATS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Stakes people can pick, in dollars.
pub const STAKES_USD: &[u32] = &[1, 2, 5, 10, 25, 50, 100];
pub const HOUSE_FEE_BPS: u32 = 500;
pub const START_RATING: i32 = 1000;
/// How long a staked lobby waits for everyone's deposit.
pub const FUNDING_MINUTES: i64 = 10;

pub(crate) fn game_ok(game: &str) -> Result<()> {
    if GAMES.contains(&game) { Ok(()) } else { Err(Error::invalid("game must be ace, kizuna or tcg")) }
}

// ---------- Orvyn ID (players) ----------

#[derive(Debug, Clone, PartialEq, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Player {
    pub account_id: String,
    pub handle: String,
    pub character: String,
    pub car: String,
    pub paint: String,
    /// From before Orvyn IDs needed an Agent ID: they can play without one.
    pub legacy: bool,
    /// Their Orvyn ID is the Agent ID linked to them.
    pub agent_id: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

pub(crate) static PAINT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#[0-9a-fA-F]{6}$").unwrap());
const RESERVED: &[&str] = &["orvyn", "vyn", "admin", "support", "official", "system", "bot", "bots", "ace", "kizuna", "tcg", "moderator", "staff"];

/// Names that could pass for Orvyn or its staff.
pub(crate) fn reserved(label: &str) -> bool {
    RESERVED.contains(&label) || label.starts_with("orvyn")
}

const PLAYER: &str = "select p.*, exists (select 1 from agent_id_links l where l.holder = 'user:' || p.account_id and l.label = p.handle) as agent_id from arena_players p";

pub async fn player(account: &str) -> Result<Option<Player>> {
    Ok(sqlx::query_as(&format!("{PLAYER} where p.account_id = $1")).bind(account.to_lowercase()).fetch_optional(db()).await?)
}

pub async fn player_by_handle(handle: &str) -> Result<Option<Player>> {
    Ok(sqlx::query_as(&format!("{PLAYER} where p.handle = $1")).bind(handle.trim_start_matches('@').to_lowercase()).fetch_optional(db()).await?)
}

/// The player behind an account, if they can play: their Orvyn ID is their linked Agent ID, or
/// they're from before that was needed.
pub async fn active_player(account: &str) -> Result<Option<Player>> {
    Ok(player(account).await?.filter(|p| p.legacy || p.agent_id))
}

/// The player behind an account, or an error telling them to link their Agent ID.
pub async fn require_player(account: &str) -> Result<Player> {
    active_player(account).await?.ok_or_else(|| Error::forbidden("Link your Binance Agent ID to play."))
}

/// Whether they're in a game now. If their Agent ID was unlinked during it, they can still finish.
pub async fn playing(account: &str) -> Result<bool> {
    Ok(sqlx::query_scalar("select exists (select 1 from arena_match_players mp join arena_matches m on m.id = mp.match_id where mp.account_id = $1 and m.status not in ('done', 'cancelled'))")
        .bind(account.to_lowercase())
        .fetch_one(db())
        .await?)
}

/// Free an Orvyn ID: from `account`, or from whoever has it. They get a placeholder, and keep
/// everything else.
pub(crate) async fn release_handle(tx: &mut sqlx::PgConnection, handle: &str, account: Option<&str>) -> Result<()> {
    sqlx::query("update arena_players set handle = $3, updated_at = now() where handle = $1 and ($2::text is null or account_id = $2)")
        .bind(handle)
        .bind(account)
        .bind(format!("player_{}", hex::encode(rand::random::<[u8; 5]>())))
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// A name just linked to `account` becomes their Orvyn ID, even if an earlier player had it.
pub(crate) async fn take_handle(tx: &mut sqlx::PgConnection, label: &str, account: &str) -> Result<()> {
    let theirs: bool = sqlx::query_scalar("select exists (select 1 from arena_players where account_id = $1 and handle = $2)").bind(account).bind(label).fetch_one(&mut *tx).await?;
    if !theirs {
        release_handle(&mut *tx, label, None).await?;
        sqlx::query("update arena_players set handle = $2, updated_at = now() where account_id = $1").bind(account).bind(label).execute(&mut *tx).await?;
    }
    Ok(())
}

pub struct PlayerUpdate<'a> {
    pub character: Option<&'a str>,
    pub car: Option<&'a str>,
    pub paint: Option<&'a str>,
}

/// Start playing under the linked Agent ID (the first time), or change the look.
pub async fn save_player(account: &str, u: PlayerUpdate<'_>) -> Result<Player> {
    let account = account.to_lowercase();
    if !crate::evm::is_address(&account) {
        return Err(Error::forbidden("Sign in with your Orvyn wallet to play."));
    }
    if let Some(c) = u.character {
        rules::cast::character(c).ok_or_else(|| Error::invalid("Pick one of the cast."))?;
    }
    if let Some(c) = u.car {
        rules::ace::car(c).ok_or_else(|| Error::invalid("Pick a car from the garage."))?;
    }
    if let Some(p) = u.paint {
        if !PAINT.is_match(p) {
            return Err(Error::invalid("Paint is a colour like #e8eef5."));
        }
    }
    let existing = player(&account).await?;
    if existing.as_ref().is_some_and(|p| !p.legacy && !p.agent_id) {
        return Err(Error::forbidden("Link your Binance Agent ID to play."));
    }
    let character = u.character.map(str::to_string).or(existing.as_ref().map(|p| p.character.clone())).unwrap_or_else(|| "akane".into());
    let car = u.car.map(str::to_string).or(existing.as_ref().map(|p| p.car.clone())).unwrap_or_else(|| rules::cast::character(&character).map_or("aurelia-gt", |c| c.car).to_string());
    let paint = u.paint.map(str::to_lowercase).or(existing.as_ref().map(|p| p.paint.clone())).unwrap_or_else(|| "#e8eef5".into());
    let mut tx = db().begin().await?;
    let updated = sqlx::query("update arena_players set character = $2, car = $3, paint = $4, updated_at = now() where account_id = $1").bind(&account).bind(&character).bind(&car).bind(&paint).execute(&mut *tx).await?;
    if updated.rows_affected() == 0 {
        // locked, so the link can't go while the player is made
        let label: Option<String> = sqlx::query_scalar("select label from agent_id_links where holder = 'user:' || $1 for update").bind(&account).fetch_optional(&mut *tx).await?;
        let label = label.ok_or_else(|| Error::forbidden("Link your Binance Agent ID to play."))?;
        release_handle(&mut tx, &label, None).await?;
        sqlx::query("insert into arena_players (account_id, handle, character, car, paint) values ($1, $2, $3, $4, $5) on conflict (account_id) do nothing")
            .bind(&account)
            .bind(&label)
            .bind(&character)
            .bind(&car)
            .bind(&paint)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    player(&account).await?.ok_or_else(|| Error::internal("the player wasn't saved"))
}

// ---------- Ratings ----------

#[derive(Debug, Clone, PartialEq, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rating {
    pub account_id: String,
    pub game: String,
    pub rating: i32,
    pub wins: i32,
    pub losses: i32,
    pub draws: i32,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Ranks by rating.
pub fn rank(rating: i32) -> &'static str {
    match rating {
        r if r >= 1800 => "Ace",
        r if r >= 1550 => "Diamond",
        r if r >= 1350 => "Platinum",
        r if r >= 1200 => "Gold",
        r if r >= 1050 => "Silver",
        r if r >= 900 => "Bronze",
        _ => "Rookie",
    }
}

/// The rating a bot of this level plays at.
pub fn bot_rating(level: &str) -> i32 {
    match level {
        "easy" => 850,
        "hard" => 1300,
        _ => 1050,
    }
}

/// Elo: the new rating after scoring `score` (1 win, 0.5 draw, 0 loss) against `opp`.
pub fn elo(r: i32, opp: i32, score: f64, k: f64) -> i32 {
    let expected = 1.0 / (1.0 + 10f64.powf((opp - r) as f64 / 400.0));
    (r as f64 + k * (score - expected)).round() as i32
}

pub async fn rating(account: &str, game: &str) -> Result<i32> {
    let r: Option<i32> = sqlx::query_scalar("select rating from arena_ratings where account_id = $1 and game = $2").bind(account).bind(game).fetch_optional(db()).await?;
    Ok(r.unwrap_or(START_RATING))
}

pub async fn ratings(account: &str) -> Result<Vec<Rating>> {
    Ok(sqlx::query_as("select * from arena_ratings where account_id = $1 order by game").bind(account.to_lowercase()).fetch_all(db()).await?)
}

/// Record one result: 1 a win, 0.5 a draw, 0 a loss, against a field rated `opp`.
pub async fn record(account: &str, game: &str, opp: i32, score: f64, k: f64) -> Result<(i32, i32)> {
    let before = rating(account, game).await?;
    let after = elo(before, opp, score, k).max(100);
    let (w, l, d) = if score > 0.6 { (1, 0, 0) } else if score < 0.4 { (0, 1, 0) } else { (0, 0, 1) };
    sqlx::query(
        "insert into arena_ratings (account_id, game, rating, wins, losses, draws) values ($1, $2, $3, $4, $5, $6)
         on conflict (account_id, game) do update set rating = $3, wins = arena_ratings.wins + $4, losses = arena_ratings.losses + $5, draws = arena_ratings.draws + $6, updated_at = now()",
    )
    .bind(account)
    .bind(game)
    .bind(after)
    .bind(w)
    .bind(l)
    .bind(d)
    .execute(db())
    .await?;
    Ok((before, after))
}

pub async fn leaderboard(game: &str, limit: i64) -> Result<Vec<Value>> {
    game_ok(game)?;
    let rows: Vec<(String, i32, i32, i32, String, String, bool)> = sqlx::query_as(
        "select p.handle, r.rating, r.wins, r.losses, p.character, p.car,
         exists (select 1 from agent_id_links l where l.holder = 'user:' || p.account_id and l.label = p.handle) from arena_ratings r join arena_players p on p.account_id = r.account_id
         where r.game = $1 and (r.wins + r.losses + r.draws) > 0 order by r.rating desc, r.wins desc limit $2",
    )
    .bind(game)
    .bind(limit.clamp(1, 100))
    .fetch_all(db())
    .await?;
    Ok(rows.into_iter().enumerate().map(|(i, (handle, rating, wins, losses, character, car, agent_id))| json!({ "place": i + 1, "handle": handle, "agentId": agent_id, "rating": rating, "rank": rank(rating), "wins": wins, "losses": losses, "character": character, "car": car })).collect())
}

/// A player's public profile: their look, ratings and recent matches.
pub async fn profile(handle: &str) -> Result<Value> {
    let p = player_by_handle(handle).await?.ok_or_else(|| Error::not_found("No player with that Orvyn ID."))?;
    let rs = ratings(&p.account_id).await?;
    let recent: Vec<(String, String, String, Option<i32>, i32, Option<String>, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "select m.id, m.game, m.mode, mp.place, m.seats, m.stake, m.created_at from arena_match_players mp join arena_matches m on m.id = mp.match_id
         where mp.account_id = $1 and m.status = 'done' order by m.ended_at desc nulls last limit 20",
    )
    .bind(&p.account_id)
    .fetch_all(db())
    .await?;
    Ok(json!({
        "handle": p.handle, "agentId": p.agent_id, "character": p.character, "car": p.car, "paint": p.paint, "since": p.created_at,
        "ratings": rs.iter().map(|r| json!({ "game": r.game, "rating": r.rating, "rank": rank(r.rating), "wins": r.wins, "losses": r.losses, "draws": r.draws })).collect::<Vec<_>>(),
        "recent": recent.into_iter().map(|(id, game, mode, place, seats, stake, at)| json!({ "id": id, "game": game, "mode": mode, "place": place, "seats": seats, "staked": stake.is_some(), "at": at })).collect::<Vec<_>>(),
    }))
}

pub fn player_view(p: &Player) -> Value {
    json!({ "handle": p.handle, "agentId": p.agent_id, "character": p.character, "car": p.car, "paint": p.paint })
}

// ---------- Matches ----------

#[derive(Debug, Clone, PartialEq, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchRow {
    pub id: String,
    pub game: String,
    /// "bot", "pvp"
    pub mode: String,
    /// waiting, funding, live, done, cancelled
    pub status: String,
    pub seats: i32,
    pub players: Value,
    pub config: Value,
    pub token: Option<String>,
    /// base units (18 decimals)
    pub stake: Option<String>,
    pub join_by: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip)]
    pub seed: String,
    pub seed_hash: String,
    #[serde(skip)]
    pub actions: Value,
    pub result: Option<Value>,
    pub winner: Option<String>,
    pub settle_tx: Option<String>,
    pub created_by: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub ended_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A seat in a match: a person (with their Orvyn ID) or a bot, and what they bring.
#[derive(Debug, Clone, PartialEq, serde::Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Seat {
    pub seat: usize,
    /// None for bots
    pub account: Option<String>,
    pub handle: String,
    pub character: String,
    /// Ace: car and paint; Kizuna: leader and deck.
    #[serde(default)]
    pub car: Option<String>,
    #[serde(default)]
    pub paint: Option<String>,
    #[serde(default)]
    pub leader: Option<String>,
    #[serde(default)]
    pub deck: Option<Vec<String>>,
    /// Bots: easy, normal, hard
    #[serde(default)]
    pub bot: Option<String>,
    /// Staked: whether their stake is in the contract.
    #[serde(default)]
    pub funded: bool,
}

pub fn seats_of(m: &MatchRow) -> Vec<Seat> {
    serde_json::from_value(m.players.clone()).unwrap_or_default()
}

pub fn new_match_id(game: &str) -> String {
    let mut b = [0u8; 9];
    rand::fill(&mut b);
    format!("{}_{}", &game[..1], B64URL.encode(b).replace('-', "x").replace('_', "y"))
}

/// A fresh seed and its hash (published at the start; the seed is revealed when the match ends,
/// so anyone can check the shuffle and the bots).
pub fn new_seed() -> (u64, String, String) {
    let mut b = [0u8; 8];
    rand::fill(&mut b);
    let seed = u64::from_le_bytes(b);
    let s = seed.to_string();
    let hash = hex::encode(Sha256::digest(s.as_bytes()));
    (seed, s, hash)
}

pub async fn get_match(id: &str) -> Result<Option<MatchRow>> {
    Ok(sqlx::query_as("select * from arena_matches where id = $1").bind(id).fetch_optional(db()).await?)
}

pub struct NewMatch<'a> {
    pub game: &'a str,
    pub mode: &'a str,
    pub status: &'a str,
    pub seats: usize,
    pub players: Vec<Seat>,
    pub config: Value,
    pub stake: Option<(String, String)>,
    pub join_by: Option<chrono::DateTime<chrono::Utc>>,
    pub created_by: &'a str,
}

pub async fn insert_match(m: NewMatch<'_>) -> Result<(MatchRow, u64)> {
    let id = new_match_id(m.game);
    let (seed, seed_s, hash) = new_seed();
    let row: MatchRow = sqlx::query_as(
        "insert into arena_matches (id, game, mode, status, seats, players, config, token, stake, join_by, seed, seed_hash, created_by, started_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, case when $4 = 'live' then now() end) returning *",
    )
    .bind(&id)
    .bind(m.game)
    .bind(m.mode)
    .bind(m.status)
    .bind(m.seats as i32)
    .bind(serde_json::to_value(&m.players)?)
    .bind(&m.config)
    .bind(m.stake.as_ref().map(|s| s.0.clone()))
    .bind(m.stake.as_ref().map(|s| s.1.clone()))
    .bind(m.join_by)
    .bind(&seed_s)
    .bind(&hash)
    .bind(m.created_by)
    .fetch_one(db())
    .await?;
    for s in m.players.iter().filter_map(|s| s.account.as_ref().map(|a| (s.seat, a))) {
        sqlx::query("insert into arena_match_players (match_id, account_id, seat) values ($1, $2, $3) on conflict do nothing").bind(&id).bind(s.1).bind(s.0 as i32).execute(db()).await?;
    }
    Ok((row, seed))
}

pub async fn set_players(id: &str, players: &[Seat]) -> Result<MatchRow> {
    for s in players.iter().filter_map(|s| s.account.as_ref().map(|a| (s.seat, a))) {
        sqlx::query("insert into arena_match_players (match_id, account_id, seat) values ($1, $2, $3) on conflict (match_id, account_id) do update set seat = $3").bind(id).bind(s.1).bind(s.0 as i32).execute(db()).await?;
    }
    let keep: Vec<String> = players.iter().filter_map(|s| s.account.clone()).collect();
    sqlx::query("delete from arena_match_players where match_id = $1 and not (account_id = any($2))").bind(id).bind(&keep).execute(db()).await?;
    Ok(sqlx::query_as("update arena_matches set players = $2 where id = $1 returning *").bind(id).bind(serde_json::to_value(players)?).fetch_one(db()).await?)
}

pub async fn set_status(id: &str, status: &str) -> Result<MatchRow> {
    Ok(sqlx::query_as("update arena_matches set status = $2, started_at = case when $2 = 'live' then coalesce(started_at, now()) else started_at end where id = $1 returning *")
        .bind(id)
        .bind(status)
        .fetch_one(db())
        .await?)
}

/// Close a match: results, places and ratings; staked matches are paid out (or refunded on a draw).
pub async fn finish_match(id: &str, places: &[(usize, u32)], winner_seat: Option<usize>, result: Value) -> Result<MatchRow> {
    let m = get_match(id).await?.ok_or_else(|| Error::not_found("no match"))?;
    if m.status == "done" || m.status == "cancelled" {
        return Ok(m);
    }
    let seats = seats_of(&m);
    let winner = winner_seat.and_then(|w| seats.iter().find(|s| s.seat == w)).map(|s| s.account.clone().unwrap_or_else(|| format!("bot:{}", s.handle)));
    let mut result = result;
    result["seed"] = json!(m.seed);
    let row: Option<MatchRow> = sqlx::query_as("update arena_matches set status = 'done', result = $2, winner = $3, ended_at = now() where id = $1 and status not in ('done', 'cancelled') returning *")
        .bind(id)
        .bind(&result)
        .bind(&winner)
        .fetch_optional(db())
        .await?;
    // closed meanwhile (cancelled, or finished elsewhere): never rate or pay it twice
    let Some(row) = row else { return get_match(id).await?.ok_or_else(|| Error::not_found("no match")) };
    for (seat, place) in places {
        if let Some(a) = seats.iter().find(|s| s.seat == *seat).and_then(|s| s.account.clone()) {
            sqlx::query("update arena_match_players set place = $3 where match_id = $1 and account_id = $2").bind(id).bind(&a).bind(*place as i32).execute(db()).await?;
        }
    }
    // Orvyn TCG ranks PLAY matches only
    if m.game == "tcg" && !tcg::ranked(&m) {
        return Ok(row);
    }
    // ratings: each person against the average of everyone else in the field
    let k = if m.mode == "bot" { 20.0 } else { 32.0 };
    let field: Vec<(Option<String>, i32, u32)> = {
        let mut v = vec![];
        for s in &seats {
            let r = match (&s.account, &s.bot) {
                (Some(a), _) => rating(a, &m.game).await?,
                (None, Some(level)) => bot_rating(level),
                _ => START_RATING,
            };
            let place = places.iter().find(|(seat, _)| *seat == s.seat).map_or(seats.len() as u32, |p| p.1);
            v.push((s.account.clone(), r, place));
        }
        v
    };
    for (i, (acct, r, place)) in field.iter().enumerate() {
        let Some(a) = acct else { continue };
        let _ = r;
        let others: Vec<&(Option<String>, i32, u32)> = field.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, f)| f).collect();
        if others.is_empty() {
            continue;
        }
        let opp = others.iter().map(|o| o.1).sum::<i32>() / others.len() as i32;
        let beaten = others.iter().filter(|o| o.2 > *place).count() as f64;
        let tied = others.iter().filter(|o| o.2 == *place).count() as f64;
        let score = (beaten + tied * 0.5) / others.len() as f64;
        record(a, &m.game, opp, score, k).await?;
    }
    if row.token.is_some() {
        let id = id.to_string();
        let winner = winner.filter(|w| !w.starts_with("bot:"));
        tokio::spawn(async move {
            if let Err(e) = stakes::pay_out(&id, winner.as_deref()).await {
                eprintln!("[arena] payout {id}: {} (retried by the sweep)", e.message);
            }
        });
    }
    Ok(row)
}

pub async fn cancel_match(id: &str, why: &str) -> Result<()> {
    let m = sqlx::query_as::<_, MatchRow>("update arena_matches set status = 'cancelled', result = $2, ended_at = now() where id = $1 and status not in ('done', 'cancelled') returning *")
        .bind(id)
        .bind(json!({ "cancelled": why }))
        .fetch_optional(db())
        .await?;
    if let Some(m) = m.filter(|m| m.token.is_some()) {
        let id = m.id.clone();
        let why = why.to_string();
        tokio::spawn(async move {
            if let Err(e) = stakes::refund(&id, &why).await {
                eprintln!("[arena] refund {id}: {} (retried by the sweep)", e.message);
            }
        });
    }
    Ok(())
}

/// What anyone may see about a match (no seed until it's over).
pub fn match_view(m: &MatchRow) -> Value {
    let mut v = serde_json::to_value(m).unwrap_or(json!({}));
    if m.status == "done" {
        v["seed"] = json!(m.seed);
    }
    v["players"] = json!(seats_of(m).iter().map(|s| json!({ "seat": s.seat, "handle": s.handle, "character": s.character, "car": s.car, "paint": s.paint, "leader": s.leader, "bot": s.bot, "funded": s.funded, "you": false })).collect::<Vec<_>>());
    v["stakeUsd"] = json!(m.stake.as_deref().map(stakes::units_to_usd));
    v["feeBps"] = json!(HOUSE_FEE_BPS);
    v
}

pub async fn history(account: &str, limit: i64) -> Result<Vec<Value>> {
    let rows: Vec<MatchRow> = sqlx::query_as(
        "select m.* from arena_matches m join arena_match_players mp on mp.match_id = m.id where mp.account_id = $1 order by m.created_at desc limit $2",
    )
    .bind(account.to_lowercase())
    .bind(limit.clamp(1, 100))
    .fetch_all(db())
    .await?;
    Ok(rows.iter().map(match_view).collect())
}

// ---------- WebSocket tickets ----------

fn mac(claim: &str) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(env().session_secret.as_bytes()).expect("hmac");
    m.update(format!("arena-ws:{claim}").as_bytes());
    B64URL.encode(m.finalize().into_bytes())
}

/// A pass for the games only, for the web view inside Orvyn's apps: it opens /api/arena and nothing
/// else (it isn't a session). One day.
pub fn games_pass(account: &str) -> String {
    let claim = format!("games.{}.{}", account.to_lowercase(), chrono::Utc::now().timestamp() + 86_400);
    format!("{}.{}", B64URL.encode(claim.as_bytes()), mac(&claim))
}

pub fn read_games_pass(pass: &str) -> Option<String> {
    let (c, sig) = pass.split_once('.')?;
    let claim = String::from_utf8(B64URL.decode(c).ok()?).ok()?;
    let parts: Vec<&str> = claim.split('.').collect();
    let ["games", account, exp] = parts[..] else { return None };
    (mac(&claim) == sig && exp.parse::<i64>().ok()? >= chrono::Utc::now().timestamp()).then(|| account.to_string())
}

/// A short-lived ticket that lets a browser connect to a match's live socket (sockets can't send
/// the app's session cookie across hosts).
pub fn ws_ticket(match_id: &str, account: &str) -> String {
    let exp = chrono::Utc::now().timestamp() + 120;
    let claim = format!("{match_id}.{}.{exp}", account.to_lowercase());
    format!("{}.{}", B64URL.encode(claim.as_bytes()), mac(&claim))
}

/// The account a ticket was issued to, if it's valid for this match.
pub fn read_ws_ticket(ticket: &str, match_id: &str) -> Option<String> {
    let (c, sig) = ticket.split_once('.')?;
    let claim = String::from_utf8(B64URL.decode(c).ok()?).ok()?;
    if mac(&claim) != sig {
        return None;
    }
    let mut parts = claim.rsplitn(3, '.');
    let exp: i64 = parts.next()?.parse().ok()?;
    let account = parts.next()?.to_string();
    let id = parts.next()?;
    (id == match_id && exp >= chrono::Utc::now().timestamp()).then_some(account)
}

/// Start the background work: turn timers, abandoned lobbies, stake funding and payouts.
pub fn start_background() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        tokio::spawn(async {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
            let mut n: u64 = 0;
            loop {
                tick.tick().await;
                n += 1;
                // every ten minutes, on its own so a slow network can't hold up the games
                if n % 600 == 60 {
                    tokio::spawn(async {
                        if let Err(e) = crate::agentid::recheck_people().await {
                            eprintln!("[agent-id] recheck: {}", e.message);
                        }
                    });
                }
                kizuna::check_timers().await;
                if n % 5 == 0 {
                    if let Err(e) = stakes::sweep().await {
                        eprintln!("[arena] sweep: {}", e.message);
                    }
                    if let Err(e) = tcg::sweep().await {
                        eprintln!("[tcg] sweep: {}", e.message);
                    }
                    if let Err(e) = lobby::sweep_quick().await {
                        eprintln!("[arena] quick sweep: {}", e.message);
                    }
                    // once a previous instance has had time to stop, pick up what a restart left
                    if n > 180
                        && let Err(e) = sweep_interrupted().await
                    {
                        eprintln!("[arena] interrupted: {}", e.message);
                    }
                    if let Err(e) = sweep_lobbies().await {
                        eprintln!("[arena] lobby sweep: {}", e.message);
                    }
                }
            }
        });
    });
}

/// Live matches this process doesn't hold: a restart dropped them. Kizuna games are rebuilt, so their
/// turn timers run even if nobody reconnects; an Ace race can't be, so it's cancelled and its stakes
/// returned (after the longest a race can take, in case it's still running somewhere).
pub async fn sweep_interrupted() -> Result<()> {
    let games: Vec<String> = sqlx::query_scalar("select id from arena_matches where status = 'live' and game = 'kizuna' and mode = 'pvp'").fetch_all(db()).await?;
    for id in games {
        kizuna::live(&id).await?;
    }
    let races: Vec<String> = sqlx::query_scalar("select id from arena_matches where status = 'live' and game = 'ace' and mode = 'pvp' and started_at < now() - interval '13 minutes'").fetch_all(db()).await?;
    for id in races {
        if ace::room(&id).is_none() {
            cancel_match(&id, "The race was interrupted.").await?;
        }
    }
    Ok(())
}

/// Free lobbies nobody joined in 30 minutes are closed.
async fn sweep_lobbies() -> Result<()> {
    let stale: Vec<String> = sqlx::query_scalar("select id from arena_matches where status = 'waiting' and token is null and created_at < now() - interval '30 minutes'").fetch_all(db()).await?;
    for id in stale {
        lobby::expire(&id, "Nobody joined.").await?;
    }
    Ok(())
}

/// The keyed hash the server uses for public, unguessable-but-stable bot names in a match.
pub fn bot_name(seed: u64, i: usize) -> String {
    let names = ["Kaito", "Yuna", "Ren", "Hana", "Sota", "Mei", "Daiki", "Aoi", "Haru", "Nao", "Riku", "Emi"];
    names[(seed as usize).wrapping_add(i * 7) % names.len()].to_string()
}

/// A match went live: start the game itself.
pub async fn start_live(m: &MatchRow) -> Result<()> {
    match m.game.as_str() {
        "kizuna" => kizuna::start(m).await,
        "ace" => ace::open(m).await,
        _ => Ok(()),
    }
}
