//! Orvyn TCG: matches, collections, decks, missions and capsules.
//!
//! **Matches** live in their database row: every action locks it, replays the match from its seed
//! and actions, and appends. Nothing is held in memory, so a restart loses nothing. Between people a
//! turn has 60 seconds; two missed in a row forfeit.
//!
//! **CORE buys cards, and nothing else.** Everyone starts with 99. More comes only from staking ORVYN:
//! the staking contract (contracts/src/OrvynStaking.sol) says how much a wallet has ever earned, and
//! what's left is 99 + earned - spent. Nothing here adds CORE or moves it, or a card, between
//! accounts: missions give XP. Odds are published with the catalog, and a capsule never holds a copy
//! that can't be used. Every change happens in one transaction under the player's row.
//!
//! **Missions** are counted from finished matches, not from counters, so nothing can be counted
//! twice; a claim is one row per mission per day. Only matches that reached round 3 count. PLAY
//! matches are ranked; duels and bots aren't, so friends can't trade wins for rank.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};

use alloy::primitives::{Address, U256};
use alloy::sol;

use super::rules::rng::Rng;
use super::rules::tcg::{self as t, Action, State};
use super::{finish_match, get_match, insert_match, require_player, seats_of, MatchRow, NewMatch, Seat};
use crate::db::db;
use crate::error::{Error, Result};
use crate::evm;

sol! {
    #[sol(rpc)]
    interface IOrvynStaking {
        function stakeOf(address account) view returns (uint256 amount, uint256 earned, uint256 daily);
        function stake(uint256 amount);
        function unstake(uint256 amount);
    }
}

pub const TURN_SECONDS: i64 = 60;
const MAX_MISSED: usize = 2;
const XP_PER_LEVEL: i32 = 100;
const COUNTS_FROM_ROUND: i32 = 3;

// ---------- Matches ----------

fn seat_of(m: &MatchRow, account: &str) -> Option<u8> {
    seats_of(m).iter().find(|s| s.account.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(account))).map(|s| s.seat as u8)
}

fn replay(m: &MatchRow) -> Result<State> {
    let seats = seats_of(m);
    let deck = |p: usize| seats.iter().find(|s| s.seat == p).and_then(|s| s.deck.clone()).unwrap_or_else(t::starter);
    let mut s = State::new([deck(0), deck(1)], m.seed.parse().map_err(|_| Error::internal("seed"))?).map_err(Error::internal)?;
    for a in m.actions.as_array().into_iter().flatten() {
        let p = a["p"].as_u64().unwrap_or(0) as u8;
        match a["k"].as_str() {
            Some("timeout") => s.timeout(),
            Some("forfeit") => s.forfeit(p),
            _ => s.act(p, &serde_json::from_value(a["a"].clone())?).map_err(Error::internal)?,
        }
    }
    Ok(s)
}

/// When the turn under way began: the last time a turn ended, or the start.
fn turn_began(m: &MatchRow) -> DateTime<Utc> {
    let ended = m.actions.as_array().into_iter().flatten().rev().find(|a| a["k"] == "timeout" || a["a"]["type"] == "endTurn").and_then(|a| a["at"].as_i64());
    ended.and_then(DateTime::from_timestamp_millis).or(m.started_at).unwrap_or(m.created_at)
}

/// The turns `p` missed in a row, up to now.
fn missed(m: &MatchRow, p: u8) -> usize {
    m.actions.as_array().into_iter().flatten().rev().filter(|a| a["p"] == p).take_while(|a| a["k"] == "timeout").count()
}

fn entry(p: u8, kind: &str, a: Option<&Action>) -> Value {
    json!({ "p": p, "k": kind, "a": a, "at": Utc::now().timestamp_millis() })
}

/// Lock the match, let `f` add entries to it, save them, and close the match if it's over.
async fn update(id: &str, f: impl FnOnce(&MatchRow, &mut State, &mut Vec<Value>) -> Result<()>) -> Result<(MatchRow, State)> {
    let mut tx = db().begin().await?;
    let mut m: MatchRow = sqlx::query_as("select * from arena_matches where id = $1 and game = 'tcg' for update").bind(id).fetch_optional(&mut *tx).await?.ok_or_else(|| Error::not_found("No such match."))?;
    if m.status != "live" && m.status != "done" {
        return Err(Error::conflict("This match hasn't started."));
    }
    let mut s = replay(&m)?;
    if m.status == "live" {
        let mut new = vec![];
        if !s.over {
            f(&m, &mut s, &mut new)?;
        }
        if !new.is_empty() {
            m = sqlx::query_as("update arena_matches set actions = actions || $2::jsonb where id = $1 returning *").bind(id).bind(json!(new)).fetch_one(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    // also picks up a match that ended just before a restart
    if s.over && m.status == "live" {
        let places: Vec<(usize, u32)> = match s.winner {
            Some(w) => vec![(w as usize, 1), (1 - w as usize, 2)],
            None => vec![(0, 1), (1, 1)],
        };
        let result = json!({ "winner": s.winner, "reason": s.reason, "rounds": s.round, "signal": [s.sides[0].signal, s.sides[1].signal], "played": [s.sides[0].played, s.sides[1].played] });
        m = finish_match(id, &places, s.winner.map(usize::from), result).await?;
    }
    Ok((m, s))
}

/// End a turn that ran out of time (people only).
fn clock(m: &MatchRow, s: &mut State, new: &mut Vec<Value>) {
    if m.mode == "pvp" && (Utc::now() - turn_began(m)).num_seconds() >= TURN_SECONDS {
        let p = s.active;
        if missed(m, p) + 1 >= MAX_MISSED {
            s.forfeit(p);
            new.push(entry(p, "forfeit", None));
        } else {
            s.timeout();
            new.push(entry(p, "timeout", None));
        }
    }
}

fn run_bot(m: &MatchRow, s: &mut State, new: &mut Vec<Value>) -> Result<()> {
    let Some(bot) = seats_of(m).into_iter().find(|x| x.account.is_none()) else { return Ok(()) };
    let (p, level) = (bot.seat as u8, bot.bot.unwrap_or_default());
    let mut rng = Rng::new(rand::random());
    while !s.over && s.active == p {
        let a = t::bot(s, p, &level, &mut rng);
        s.act(p, &a).map_err(Error::internal)?;
        new.push(entry(p, "act", Some(&a)));
    }
    Ok(())
}

fn view_of(m: &MatchRow, s: &State, account: Option<&str>) -> Value {
    let me = account.and_then(|a| seat_of(m, a));
    let left = (m.mode == "pvp" && !s.over).then(|| (TURN_SECONDS - (Utc::now() - turn_began(m)).num_seconds()).max(0));
    json!({
        "id": m.id, "seat": me, "game": s.view(me), "secondsLeft": left, "ranked": ranked(m), "bot": m.mode == "bot",
        // how far along the match is: an older answer arriving late is ignored
        "version": m.actions.as_array().map_or(0, Vec::len),
        "players": seats_of(m).iter().map(|x| json!({ "seat": x.seat, "handle": x.handle, "character": x.character, "bot": x.bot })).collect::<Vec<_>>(),
    })
}

/// Only PLAY matches move ratings.
pub fn ranked(m: &MatchRow) -> bool {
    m.mode == "pvp" && m.config["quick"] == true
}

pub async fn view(id: &str, account: Option<&str>) -> Result<Value> {
    let (m, s) = update(id, |m, s, new| {
        clock(m, s, new);
        Ok(())
    })
    .await?;
    Ok(view_of(&m, &s, account))
}

pub async fn act(id: &str, account: &str, action: &Action) -> Result<Value> {
    let (m, s) = update(id, |m, s, new| {
        let p = seat_of(m, account).ok_or_else(|| Error::forbidden("You aren't in this match."))?;
        clock(m, s, new);
        if !new.is_empty() {
            // too late: the turn is over (and that's saved)
            return Ok(());
        }
        s.act(p, action).map_err(Error::invalid)?;
        new.push(entry(p, "act", Some(action)));
        run_bot(m, s, new)
    })
    .await?;
    Ok(view_of(&m, &s, Some(account)))
}

/// Every few seconds: clocks nobody is watching, and bot matches left for a day.
pub async fn sweep() -> Result<()> {
    let ids: Vec<String> = sqlx::query_scalar("select id from arena_matches where game = 'tcg' and status = 'live' and mode = 'pvp'").fetch_all(db()).await?;
    for id in ids {
        if let Err(e) = view(&id, None).await {
            eprintln!("[tcg] {id}: {}", e.message);
        }
    }
    let stale: Vec<String> = sqlx::query_scalar("select id from arena_matches where game = 'tcg' and ((status = 'live' and mode = 'bot' and created_at < now() - interval '1 day') or (status = 'waiting' and config->'quick' = 'true' and created_at < now() - interval '90 seconds'))").fetch_all(db()).await?;
    for id in stale {
        super::lobby::expire(&id, "Nobody was free to play. Try again, or play a bot.").await?;
    }
    Ok(())
}

pub async fn bot_match(account: &str, deck_id: Option<&str>, level: &str) -> Result<Value> {
    let p = require_player(account).await?;
    let level = if matches!(level, "easy" | "hard") { level } else { "normal" };
    let cast = super::rules::cast::CAST;
    let c = &cast[rand::random_range(0..cast.len())];
    let seat = |seat, account, handle: &str, character: &str, deck, bot| Seat { seat, account, handle: handle.into(), character: character.into(), car: None, paint: None, leader: None, deck: Some(deck), bot, funded: false };
    let players = vec![seat(0, Some(p.account_id.clone()), &p.handle, &p.character, deck_for(&p.account_id, deck_id).await?, None), seat(1, None, c.name, c.id, t::bot_deck(level), Some(level.into()))];
    let (m, _) = insert_match(NewMatch { game: "tcg", mode: "bot", status: "live", seats: 2, players, config: json!({ "level": level }), stake: None, join_by: None, created_by: &p.account_id }).await?;
    // the bot may go first
    let (m, s) = update(&m.id, run_bot).await?;
    Ok(view_of(&m, &s, Some(&p.account_id)))
}

// ---------- CORE, from staking ORVYN ----------

/// The staking contract and the token. None until ORVYN has launched and both are set.
fn staking() -> Option<(Address, Address)> {
    let c = std::env::var("ORVYN_STAKING_CONTRACT").ok()?.parse().ok()?;
    Some((c, crate::orvyn_token::contract()?.parse().ok()?))
}

fn whole(n: U256) -> i32 {
    i32::try_from(n / U256::from(10u64).pow(U256::from(18))).unwrap_or(i32::MAX - 1_000)
}

/// What the contract says about a wallet's stake. None: staking isn't open, or it can't be read now.
async fn stake_of(account: &str) -> Option<(U256, i32, f64)> {
    let (c, _) = staking()?;
    let s = IOrvynStaking::new(c, evm::bsc()).stakeOf(evm::parse_address(account).ok()?).call().await.ok()?;
    let daily = (s.daily / U256::from(10u64).pow(U256::from(15))).to::<u64>() as f64 / 1000.0;
    Some((s.amount, whole(s.earned), daily))
}

/// The calls that stake or unstake whole ORVYN, for the player's own wallet.
pub fn staking_calls(action: &str, amount: u64) -> Result<crate::billing::Calls> {
    use crate::billing::{Call, Calls};
    use alloy::sol_types::SolCall;
    let (c, token) = staking().ok_or_else(|| Error::unavailable("Staking opens when ORVYN launches."))?;
    if !(1..=1_000_000_000).contains(&amount) {
        return Err(Error::invalid("Enter how much ORVYN."));
    }
    let units = U256::from(amount) * U256::from(10u64).pow(U256::from(18));
    let call = |to: Address, data: Vec<u8>| Call { to: format!("{to:#x}"), data: format!("0x{}", hex::encode(data)), value: "0".into() };
    let calls = match action {
        "stake" => vec![call(token, evm::IERC20::approveCall { spender: c, amount: units }.abi_encode()), call(c, IOrvynStaking::stakeCall { amount: units }.abi_encode())],
        "unstake" => vec![call(c, IOrvynStaking::unstakeCall { amount: units }.abi_encode())],
        _ => return Err(Error::invalid("action is stake or unstake")),
    };
    Ok(Calls { chain_id: evm::BSC.chain_id, amount: None, calls })
}

// ---------- The player's things ----------

/// The player's row, locked, made (with the starter cards) the first time: the CORE they have, and
/// capsules since an epic. What the contract says they've earned only ever goes up, so the last
/// figure stands when it can't be read.
async fn lock(tx: &mut PgConnection, account: &str, earned: Option<i32>) -> Result<(i32, i32)> {
    let new = sqlx::query("insert into tcg_players (account_id) values ($1) on conflict do nothing").bind(account).execute(&mut *tx).await?;
    if new.rows_affected() == 1 {
        for id in t::starter() {
            add_card(tx, account, &id).await?;
        }
    }
    let (earned, spent, since): (i32, i32, i32) =
        sqlx::query_as("update tcg_players set earned = greatest(earned, $2) where account_id = $1 returning earned, spent, since_epic").bind(account).bind(earned.unwrap_or(0)).fetch_one(&mut *tx).await?;
    Ok((t::STARTING_CORE as i32 + earned - spent, since))
}

async fn add_card(tx: &mut PgConnection, account: &str, id: &str) -> Result<()> {
    sqlx::query("insert into tcg_cards (account_id, card, count) values ($1, $2, 1) on conflict (account_id, card) do update set count = tcg_cards.count + 1").bind(account).bind(id).execute(&mut *tx).await?;
    Ok(())
}

async fn owned(tx: &mut PgConnection, account: &str) -> Result<std::collections::HashMap<String, i32>> {
    Ok(sqlx::query_as::<_, (String, i32)>("select card, count from tcg_cards where account_id = $1").bind(account).fetch_all(&mut *tx).await?.into_iter().collect())
}

/// Everything for the game's home: CORE, cards, decks, missions, and a match to go back to.
pub async fn home(account: &str) -> Result<Value> {
    let p = require_player(account).await?;
    let stake = stake_of(&p.account_id).await;
    let mut tx = db().begin().await?;
    let (core, since) = lock(&mut tx, &p.account_id, stake.map(|s| s.1)).await?;
    let cards = owned(&mut tx, &p.account_id).await?;
    let xp = xp(&mut tx, &p.account_id).await?;
    let missions = missions(&mut tx, &p.account_id, cards.len() as i64).await?;
    tx.commit().await?;
    let decks: Vec<(String, String, Value)> = sqlx::query_as("select id, name, cards from tcg_decks where account_id = $1 order by updated_at desc").bind(&p.account_id).fetch_all(db()).await?;
    let live: Option<String> = sqlx::query_scalar("select m.id from arena_matches m join arena_match_players x on x.match_id = m.id where x.account_id = $1 and m.game = 'tcg' and m.status = 'live' order by m.created_at desc limit 1").bind(&p.account_id).fetch_optional(db()).await?;
    Ok(json!({
        "core": core, "cards": cards, "level": 1 + xp / XP_PER_LEVEL, "xp": xp % XP_PER_LEVEL, "xpPerLevel": XP_PER_LEVEL,
        "capsule": capsule_info(since, &cards),
        "staking": { "open": staking().is_some(), "minimum": 1000, "staked": stake.map(|s| whole(s.0)), "perDay": stake.map(|s| s.2) }, "starter": t::starter(), "missions": missions, "live": live,
        "decks": decks.into_iter().map(|(id, name, cards)| json!({ "id": id, "name": name, "cards": cards })).collect::<Vec<_>>(),
    }))
}

fn copies(have: &std::collections::HashMap<String, i32>) -> impl Fn(&str) -> u32 + '_ {
    |id| have.get(id).copied().unwrap_or(0).max(0) as u32
}

/// The next capsule: its price, how many cards, and the guarantee (while there's an epic to find).
fn capsule_info(since: i32, have: &std::collections::HashMap<String, i32>) -> Value {
    let n = copies(have);
    let missing = t::missing(&n);
    let epics = t::CARDS.iter().any(|c| matches!(c.rarity, t::Rarity::Epic | t::Rarity::Legendary) && n(c.id) < t::max_copies(c));
    json!({ "cost": t::capsule_cost(missing), "cards": missing.min(t::CAPSULE_CARDS), "untilEpic": epics.then_some((t::PITY - since).max(1)) })
}

/// A deck to play with: a saved one, checked against what they own, or the starter.
pub async fn deck_for(account: &str, id: Option<&str>) -> Result<Vec<String>> {
    let Some(id) = id.filter(|d| !d.is_empty() && *d != "starter") else { return Ok(t::starter()) };
    let v: Value = sqlx::query_scalar("select cards from tcg_decks where account_id = $1 and id = $2").bind(account).bind(id).fetch_optional(db()).await?.ok_or_else(|| Error::not_found("That deck isn't saved."))?;
    let deck: Vec<String> = serde_json::from_value(v)?;
    let mut c = db().acquire().await?;
    let have = owned(&mut c, account).await?;
    t::check_deck(&deck, Some(&|id| have.get(id).copied().unwrap_or(0) as u32)).map_err(Error::invalid)?;
    Ok(deck)
}

pub async fn save_deck(account: &str, id: Option<&str>, name: &str, deck: &[String]) -> Result<Value> {
    let p = require_player(account).await?;
    let name: String = name.trim().chars().take(40).collect();
    if name.is_empty() {
        return Err(Error::invalid("Name the deck."));
    }
    let mut tx = db().begin().await?;
    lock(&mut tx, &p.account_id, None).await?;
    let have = owned(&mut tx, &p.account_id).await?;
    t::check_deck(deck, Some(&|id| have.get(id).copied().unwrap_or(0) as u32)).map_err(Error::invalid)?;
    let id = match id {
        Some(id) => {
            let n = sqlx::query("update tcg_decks set name = $3, cards = $4, updated_at = now() where account_id = $1 and id = $2").bind(&p.account_id).bind(id).bind(&name).bind(json!(deck)).execute(&mut *tx).await?;
            if n.rows_affected() == 0 {
                return Err(Error::not_found("That deck isn't saved."));
            }
            id.to_string()
        }
        None => {
            let count: i64 = sqlx::query_scalar("select count(*) from tcg_decks where account_id = $1").bind(&p.account_id).fetch_one(&mut *tx).await?;
            if count >= 20 {
                return Err(Error::invalid("You can keep 20 decks."));
            }
            let id = super::new_match_id("deck");
            sqlx::query("insert into tcg_decks (account_id, id, name, cards) values ($1, $2, $3, $4)").bind(&p.account_id).bind(&id).bind(&name).bind(json!(deck)).execute(&mut *tx).await?;
            id
        }
    };
    tx.commit().await?;
    Ok(json!({ "id": id, "name": name, "cards": deck }))
}

pub async fn delete_deck(account: &str, id: &str) -> Result<()> {
    sqlx::query("delete from tcg_decks where account_id = $1 and id = $2").bind(account.to_lowercase()).bind(id).execute(db()).await?;
    Ok(())
}

// ---------- Missions ----------

/// (id, daily, goal, XP, what to do)
pub const MISSIONS: &[(&str, bool, i64, i32, &str)] = &[
    ("play-1", true, 1, 20, "Finish a match"),
    ("win-1", true, 1, 30, "Win a match"),
    ("cards-15", true, 15, 30, "Play 15 cards"),
    ("ranked-1", true, 1, 40, "Win a match in PLAY"),
    ("first-win", false, 1, 100, "Win your first match"),
    ("duel", false, 1, 50, "Finish a duel with a friend"),
    ("deck", false, 1, 50, "Save a deck"),
    ("collect-20", false, 20, 150, "Collect 20 different cards"),
    ("ranked-10", false, 10, 150, "Win 10 matches in PLAY"),
];

fn today() -> String {
    Utc::now().format("%Y-%m-%d").to_string()
}

async fn missions(tx: &mut PgConnection, account: &str, cards: i64) -> Result<Vec<Value>> {
    let r = sqlx::query(
        "with g as (
           select m.mode, coalesce((m.config->>'quick')::boolean, false) as quick, x.place = 1 and m.winner = $1 as won,
                  coalesce((m.result->'played'->>x.seat)::int, 0) as played, (m.ended_at at time zone 'utc')::date = (now() at time zone 'utc')::date as today
           from arena_matches m join arena_match_players x on x.match_id = m.id
           where x.account_id = $1 and m.game = 'tcg' and m.status = 'done' and (m.result->>'rounds')::int >= $2)
         select count(*) filter (where today) as play_today, count(*) filter (where today and won) as win_today,
                coalesce(sum(played) filter (where today), 0)::bigint as cards_today, count(*) filter (where today and won and quick) as ranked_today,
                count(*) filter (where won) as wins, count(*) filter (where won and quick) as ranked_wins,
                count(*) filter (where mode = 'pvp' and not quick) as duels,
                (select count(*) from tcg_decks where account_id = $1) as decks
         from g",
    )
    .bind(account)
    .bind(COUNTS_FROM_ROUND)
    .fetch_one(&mut *tx)
    .await?;
    let day = today();
    let claimed: Vec<String> = sqlx::query_scalar("select mission from tcg_claims where account_id = $1 and period in ('once', $2)").bind(account).bind(&day).fetch_all(&mut *tx).await?;
    let mut out = vec![];
    for (id, daily, goal, xp, text) in MISSIONS {
        let done: i64 = match *id {
            "play-1" => r.try_get("play_today")?,
            "win-1" => r.try_get("win_today")?,
            "cards-15" => r.try_get("cards_today")?,
            "ranked-1" => r.try_get("ranked_today")?,
            "first-win" => r.try_get("wins")?,
            "duel" => r.try_get("duels")?,
            "deck" => r.try_get("decks")?,
            "ranked-10" => r.try_get("ranked_wins")?,
            _ => cards,
        };
        out.push(json!({ "id": id, "daily": daily, "goal": goal, "done": done.min(*goal), "xp": xp, "text": text, "claimed": claimed.iter().any(|c| c == id) }));
    }
    Ok(out)
}

/// XP, added up from the missions claimed.
async fn xp(tx: &mut PgConnection, account: &str) -> Result<i32> {
    let claimed: Vec<String> = sqlx::query_scalar("select mission from tcg_claims where account_id = $1").bind(account).fetch_all(&mut *tx).await?;
    Ok(claimed.iter().filter_map(|c| MISSIONS.iter().find(|m| m.0 == c)).map(|m| m.3).sum())
}

/// Claim a finished mission for its XP. Claiming it twice counts once.
pub async fn claim(account: &str, mission: &str) -> Result<Value> {
    let p = require_player(account).await?;
    let (id, daily, _, _, _) = MISSIONS.iter().find(|m| m.0 == mission).ok_or_else(|| Error::not_found("No such mission."))?;
    let mut tx = db().begin().await?;
    lock(&mut tx, &p.account_id, None).await?;
    let cards = owned(&mut tx, &p.account_id).await?.len() as i64;
    let all = missions(&mut tx, &p.account_id, cards).await?;
    let m = all.iter().find(|m| m["id"] == *id).ok_or_else(|| Error::internal("mission"))?;
    if m["claimed"] == true {
        return Err(Error::conflict("You've already claimed this."));
    }
    if m["done"] != m["goal"] {
        return Err(Error::conflict("This mission isn't finished yet."));
    }
    let n = sqlx::query("insert into tcg_claims (account_id, mission, period) values ($1, $2, $3) on conflict do nothing").bind(&p.account_id).bind(id).bind(if *daily { today() } else { "once".into() }).execute(&mut *tx).await?;
    if n.rows_affected() == 0 {
        return Err(Error::conflict("You've already claimed this."));
    }
    let xp = xp(&mut tx, &p.account_id).await?;
    tx.commit().await?;
    Ok(json!({ "xp": xp }))
}

// ---------- Capsules ----------

/// Open a capsule. `key` is the client's own id for this opening: sending it again (after a lost
/// connection) returns the same capsule and doesn't charge again.
pub async fn open_capsule(account: &str, key: &str) -> Result<Value> {
    let p = require_player(account).await?;
    if !(8..=64).contains(&key.len()) {
        return Err(Error::invalid("key is 8 to 64 characters"));
    }
    let earned = stake_of(&p.account_id).await.map(|s| s.1);
    let mut tx = db().begin().await?;
    let (core, since) = lock(&mut tx, &p.account_id, earned).await?;
    let before: Option<Value> = sqlx::query_scalar("select result from tcg_capsules where account_id = $1 and key = $2").bind(&p.account_id).bind(key).fetch_optional(&mut *tx).await?;
    if let Some(r) = before {
        return Ok(r);
    }
    let mut have = owned(&mut tx, &p.account_id).await?;
    let cost = t::capsule_cost(t::missing(&copies(&have))) as i32;
    if cost == 0 {
        return Err(Error::conflict("You have every card."));
    }
    if core < cost {
        return Err(Error::conflict(format!("This capsule is {cost} CORE and you have {core}. Stake ORVYN to earn more.")));
    }
    // the system's own randomness, not a seed anyone could predict
    let pulled = t::capsule(since, &copies(&have), |n| rand::random_range(0..n));
    let mut cards = vec![];
    for c in &pulled {
        let n = have.entry(c.id.to_string()).or_insert(0);
        *n += 1;
        cards.push(json!({ "card": c.id, "new": *n == 1 }));
        add_card(&mut tx, &p.account_id, c.id).await?;
    }
    let lucky = pulled.iter().any(|c| matches!(c.rarity, t::Rarity::Epic | t::Rarity::Legendary));
    let since = if lucky { 0 } else { since + 1 };
    sqlx::query("update tcg_players set spent = spent + $2, since_epic = $3 where account_id = $1").bind(&p.account_id).bind(cost).bind(since).execute(&mut *tx).await?;
    let result = json!({ "cards": cards, "cost": cost, "core": core - cost });
    sqlx::query("insert into tcg_capsules (account_id, key, result) values ($1, $2, $3)").bind(&p.account_id).bind(key).bind(&result).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(result)
}

/// The match behind a lobby the player is leaving: a live one is conceded.
pub async fn concede(id: &str, account: &str) -> Result<()> {
    if get_match(id).await?.is_some_and(|m| m.status == "live") {
        act(id, account, &Action::Concede).await?;
    }
    Ok(())
}
