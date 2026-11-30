//! Live Kizuna games: held in memory, every action appended to the match row.
//!
//! A game is rebuilt from its seed and its actions whenever it isn't in memory (after a restart),
//! so nothing is lost. Bots play their turns here, one action at a time with a short pause, so
//! people can follow them. People have 75 seconds a turn against other people; three timeouts in a
//! row forfeit the game.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex};

use super::rules::kizuna::bot::{self, Level};
use super::rules::kizuna::{cards, Action, State};
use super::rules::rng::Rng;
use super::{finish_match, get_match, seats_of, MatchRow, Seat};
use crate::db::db;
use crate::error::{Error, Result};

pub const TURN_SECONDS: u64 = 75;
const BOT_PAUSE: Duration = Duration::from_millis(900);
const MAX_TIMEOUTS: u8 = 3;

pub struct Live {
    pub id: String,
    pub state: State,
    pub seats: Vec<Seat>,
    bot: Option<(u8, Level)>,
    rng: Rng,
    pub tx: broadcast::Sender<usize>,
    pub deadline: Option<Instant>,
    timeouts: [u8; 2],
    bot_running: bool,
    finished: bool,
}

type Shared = Arc<Mutex<Live>>;

static LIVE: LazyLock<std::sync::Mutex<HashMap<String, Shared>>> = LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn seat_of(live: &Live, account: &str) -> Option<u8> {
    live.seats.iter().find(|s| s.account.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(account))).map(|s| s.seat as u8)
}

fn deck_of(s: &Seat) -> Vec<String> {
    s.deck.clone().unwrap_or_else(|| cards::starter_deck(s.leader.as_deref().unwrap_or("akane")).into_iter().map(String::from).collect())
}

fn build(m: &MatchRow) -> Result<Live> {
    let mut seats = seats_of(m);
    seats.sort_by_key(|s| s.seat);
    if seats.len() != 2 {
        return Err(Error::internal("a Kizuna game has two seats"));
    }
    let seed: u64 = m.seed.parse().map_err(|_| Error::internal("bad seed"))?;
    let leaders = [seats[0].leader.clone().unwrap_or_else(|| "akane".into()), seats[1].leader.clone().unwrap_or_else(|| "akane".into())];
    let mut state = State::new([&leaders[0], &leaders[1]], [deck_of(&seats[0]), deck_of(&seats[1])], seed).map_err(Error::invalid)?;
    let mut timeouts = [0u8; 2];
    for a in m.actions.as_array().cloned().unwrap_or_default() {
        let p = a["p"].as_u64().unwrap_or(0) as u8;
        if a["timeout"] == true {
            state.timeout();
            timeouts[p as usize] += 1;
        } else if let Ok(action) = serde_json::from_value::<Action>(a["a"].clone()) {
            let _ = state.act(p, &action);
            timeouts[p as usize] = 0;
        }
    }
    let bot = seats.iter().find(|s| s.account.is_none()).map(|s| (s.seat as u8, Level::parse(s.bot.as_deref().unwrap_or("normal"))));
    let (tx, _) = broadcast::channel(64);
    let deadline = if bot.is_none() { Some(Instant::now() + Duration::from_secs(TURN_SECONDS)) } else { None };
    let actions = m.actions.as_array().map_or(0, |a| a.len()) as u64;
    Ok(Live { id: m.id.clone(), state, seats, bot, rng: Rng::new(seed ^ 0x6b69_7a75 ^ actions), tx, deadline, timeouts, bot_running: false, finished: m.status == "done" })
}

/// The live game, loading it if needed.
pub async fn live(id: &str) -> Result<Shared> {
    if let Some(l) = LIVE.lock().unwrap().get(id).cloned() {
        return Ok(l);
    }
    let m = get_match(id).await?.filter(|m| m.game == "kizuna").ok_or_else(|| Error::not_found("No such game."))?;
    if m.status != "live" && m.status != "done" {
        return Err(Error::conflict("This game hasn't started."));
    }
    let shared = Arc::new(Mutex::new(build(&m)?));
    let shared = LIVE.lock().unwrap().entry(id.to_string()).or_insert(shared).clone();
    kick_bot(shared.clone()).await;
    Ok(shared)
}

/// A match just went live: load it, and let the bot move if it goes first.
pub async fn start(m: &MatchRow) -> Result<()> {
    let l = live(&m.id).await?;
    kick_bot(l).await;
    Ok(())
}

async fn persist(id: &str, entry: Value) -> Result<()> {
    sqlx::query("update arena_matches set actions = actions || $2::jsonb where id = $1").bind(id).bind(json!([entry])).execute(db()).await?;
    Ok(())
}

/// After any change: tell everyone watching, close the game if it's over, run the bot if it's its turn.
async fn after(shared: Shared) {
    let (over, seq, id, result) = {
        let mut l = shared.lock().await;
        let seq = l.state.log.len();
        let _ = l.tx.send(seq);
        if !l.state.over && l.bot.is_none() {
            l.deadline = Some(Instant::now() + Duration::from_secs(TURN_SECONDS));
        }
        let over = l.state.over && !l.finished;
        if over {
            l.finished = true;
        }
        (over, seq, l.id.clone(), (l.state.winner, l.state.reason.clone(), l.state.turn, l.state.sides[0].hp, l.state.sides[1].hp))
    };
    let _ = seq;
    if over {
        let (winner, reason, turns, hp0, hp1) = result;
        let places: Vec<(usize, u32)> = match winner {
            Some(w) => vec![(w as usize, 1), (1 - w as usize, 2)],
            None => vec![(0, 1), (1, 1)],
        };
        if let Err(e) = finish_match(&id, &places, winner.map(|w| w as usize), json!({ "winner": winner, "reason": reason, "turns": turns, "hp": [hp0, hp1] })).await {
            eprintln!("[arena] finish {id}: {}", e.message);
        }
        LIVE.lock().unwrap().remove(&id);
        return;
    }
    kick_bot(shared).await;
}

fn kick_bot(shared: Shared) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        {
            let mut l = shared.lock().await;
            let Some((seat, _)) = l.bot else { return };
            if l.state.over || l.state.active != seat || l.bot_running {
                return;
            }
            l.bot_running = true;
        }
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(BOT_PAUSE).await;
                let (entry, id, done) = {
                    let mut l = shared.lock().await;
                    let Some((seat, level)) = l.bot else { break };
                    if l.state.over || l.state.active != seat {
                        l.bot_running = false;
                        break;
                    }
                    let mut rng = l.rng.clone();
                    let a = bot::choose(&l.state, seat, level, &mut rng);
                    l.rng = rng;
                    let a = if l.state.act(seat, &a).is_ok() {
                        a
                    } else {
                        let _ = l.state.act(seat, &Action::EndTurn);
                        Action::EndTurn
                    };
                    let done = matches!(a, Action::EndTurn) || l.state.over || l.state.active != seat;
                    if done {
                        l.bot_running = false;
                    }
                    (json!({ "p": seat, "a": a }), l.id.clone(), done)
                };
                if let Err(e) = persist(&id, entry).await {
                    eprintln!("[arena] save {id}: {}", e.message);
                }
                if done {
                    after(shared.clone()).await;
                    break;
                }
                let l = shared.lock().await;
                let _ = l.tx.send(l.state.log.len());
            }
        });
    })
}

/// A person's action. Returns their view afterwards.
pub async fn act(id: &str, account: &str, action: Action) -> Result<Value> {
    let shared = live(id).await?;
    let entry = {
        let mut l = shared.lock().await;
        let seat = seat_of(&l, account).ok_or_else(|| Error::forbidden("You aren't playing in this game."))?;
        l.state.act(seat, &action).map_err(Error::invalid)?;
        l.timeouts[seat as usize] = 0;
        json!({ "p": seat, "a": action })
    };
    persist(id, entry).await?;
    after(shared.clone()).await;
    view(id, Some(account), 0).await
}

/// What `account` (or a spectator) sees, with the events since `since`.
pub async fn view(id: &str, account: Option<&str>, since: usize) -> Result<Value> {
    let shared = live(id).await?;
    let l = shared.lock().await;
    let me = account.and_then(|a| seat_of(&l, a));
    let seat = me.unwrap_or(0);
    let mut game = l.state.view(seat);
    if me.is_none() {
        game["sides"][seat as usize]["hand"] = Value::Null;
        game["legal"] = json!([]);
    }
    let events: Vec<_> = l.state.log.iter().skip(since).map(|e| super::rules::kizuna::hide(e, if me.is_some() { seat } else { 9 })).collect();
    Ok(json!({
        "id": l.id,
        "seat": me,
        "game": game,
        "events": events,
        "since": since,
        "players": l.seats.iter().map(|s| json!({ "seat": s.seat, "handle": s.handle, "character": s.character, "leader": s.leader, "bot": s.bot })).collect::<Vec<_>>(),
        "secondsLeft": l.deadline.filter(|_| !l.state.over).map(|d| d.saturating_duration_since(Instant::now()).as_secs()),
        "timeouts": l.timeouts,
    }))
}

/// A receiver that wakes when something happens in the game.
pub async fn subscribe(id: &str) -> Result<broadcast::Receiver<usize>> {
    Ok(live(id).await?.lock().await.tx.subscribe())
}

/// Every second: end turns that ran out of time (three in a row forfeits).
pub async fn check_timers() {
    let games: Vec<Shared> = LIVE.lock().unwrap().values().cloned().collect();
    for shared in games {
        let entry = {
            let mut l = shared.lock().await;
            if l.state.over || l.bot.is_some() || l.deadline.is_none_or(|d| d > Instant::now()) {
                continue;
            }
            let p = l.state.active;
            l.timeouts[p as usize] += 1;
            if l.timeouts[p as usize] >= MAX_TIMEOUTS {
                let _ = l.state.act(p, &Action::Concede);
                (json!({ "p": p, "a": Action::Concede }), l.id.clone())
            } else {
                l.state.timeout();
                (json!({ "p": p, "timeout": true }), l.id.clone())
            }
        };
        if let Err(e) = persist(&entry.1, entry.0).await {
            eprintln!("[arena] save {}: {}", entry.1, e.message);
        }
        after(shared).await;
    }
}

/// Resolve a player's deck: one of their saved decks, or the leader's starter deck.
pub async fn deck_for(account: &str, leader: &str, deck_id: Option<&str>) -> Result<Vec<String>> {
    if cards::leader(leader).is_none() {
        return Err(Error::invalid("Pick a leader."));
    }
    let Some(id) = deck_id.filter(|d| !d.is_empty() && *d != "starter") else {
        return Ok(cards::starter_deck(leader).into_iter().map(String::from).collect());
    };
    let row: Option<(String, Value)> = sqlx::query_as("select leader, cards from kizuna_decks where account_id = $1 and id = $2").bind(account).bind(id).fetch_optional(db()).await?;
    let (deck_leader, cards_v) = row.ok_or_else(|| Error::not_found("That deck isn't saved."))?;
    if deck_leader != leader {
        return Err(Error::invalid("That deck is for another leader."));
    }
    let deck: Vec<String> = serde_json::from_value(cards_v).unwrap_or_default();
    cards::check_deck(leader, &deck).map_err(Error::invalid)?;
    Ok(deck)
}

pub async fn decks(account: &str) -> Result<Vec<Value>> {
    let rows: Vec<(String, String, String, Value, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("select id, name, leader, cards, updated_at from kizuna_decks where account_id = $1 order by updated_at desc").bind(account).fetch_all(db()).await?;
    Ok(rows.into_iter().map(|(id, name, leader, cards, at)| json!({ "id": id, "name": name, "leader": leader, "cards": cards, "updatedAt": at })).collect())
}

pub async fn save_deck(account: &str, id: Option<&str>, name: &str, leader: &str, deck: Vec<String>) -> Result<Value> {
    cards::check_deck(leader, &deck).map_err(Error::invalid)?;
    let name: String = name.trim().chars().take(40).collect();
    if name.is_empty() {
        return Err(Error::invalid("Name the deck."));
    }
    let count: i64 = sqlx::query_scalar("select count(*) from kizuna_decks where account_id = $1").bind(account).fetch_one(db()).await?;
    let id = match id {
        Some(i) => i.to_string(),
        None if count >= 20 => return Err(Error::invalid("You can keep 20 decks.")),
        None => super::new_match_id("deck"),
    };
    sqlx::query(
        "insert into kizuna_decks (account_id, id, name, leader, cards) values ($1, $2, $3, $4, $5)
         on conflict (account_id, id) do update set name = $3, leader = $4, cards = $5, updated_at = now()",
    )
    .bind(account)
    .bind(&id)
    .bind(&name)
    .bind(leader)
    .bind(json!(deck))
    .execute(db())
    .await?;
    Ok(json!({ "id": id, "name": name, "leader": leader, "cards": deck }))
}

pub async fn delete_deck(account: &str, id: &str) -> Result<()> {
    sqlx::query("delete from kizuna_decks where account_id = $1 and id = $2").bind(account).bind(id).execute(db()).await?;
    Ok(())
}

/// A game against a bot: who goes first is a coin flip.
pub async fn bot_game(account: &str, leader: &str, deck_id: Option<&str>, level: &str) -> Result<MatchRow> {
    let p = super::require_player(account).await?;
    let deck = deck_for(account, leader, deck_id).await?;
    let level = match level {
        "easy" | "normal" | "hard" => level,
        _ => "normal",
    };
    let mut flip = [0u8; 1];
    rand::fill(&mut flip);
    let me_first = flip[0] & 1 == 0;
    let bot_leader = {
        let mut b = [0u8; 1];
        rand::fill(&mut b);
        cards::LEADERS[b[0] as usize % cards::LEADERS.len()].id
    };
    let bot_char = super::rules::cast::character(bot_leader).map_or("ryuji", |c| c.id);
    let me = Seat { seat: if me_first { 0 } else { 1 }, account: Some(p.account_id.clone()), handle: p.handle.clone(), character: leader.into(), car: None, paint: None, leader: Some(leader.into()), deck: Some(deck), bot: None, funded: false };
    let bot = Seat {
        seat: if me_first { 1 } else { 0 },
        account: None,
        handle: super::rules::cast::character(bot_char).map_or("Bot".into(), |c| c.name.to_string()),
        character: bot_char.into(),
        car: None,
        paint: None,
        leader: Some(bot_leader.into()),
        deck: None,
        bot: Some(level.into()),
        funded: false,
    };
    let (m, _) = super::insert_match(super::NewMatch { game: "kizuna", mode: "bot", status: "live", seats: 2, players: vec![me, bot], config: json!({ "level": level }), stake: None, join_by: None, created_by: &p.account_id }).await?;
    start(&m).await?;
    Ok(m)
}
