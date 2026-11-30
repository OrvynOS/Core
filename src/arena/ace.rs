//! Live Ace races, and solo races against bots.
//!
//! **Live races** (people, plus bots in free races): each player streams their input bytes over
//! the match socket. The server keeps each car's input log and steps every car up to the race
//! clock, 20 times a second, then sends everyone the positions. A car whose inputs are late is
//! driven on its last input (then coasts), and its player is sent the bytes the server used so
//! their own picture re-runs from them. Results are the server's own simulation.
//!
//! **Solo races** run in the browser (the same physics, in WebAssembly). The server picks the seed
//! and the bots when the race starts; at the finish the player sends their inputs, and the server
//! replays their car and the bots to place them.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex};

use super::rules::ace::{self, Bot, Car, Input, Track, COUNTDOWN, HZ, MAX_TICKS};
use super::{finish_match, get_match, seats_of, MatchRow, Seat};
use crate::db::db;
use crate::error::{Error, Result};

/// Wait this long for everyone to connect before the lights.
const GATHER: Duration = Duration::from_secs(12);
/// Inputs may arrive this late before the server drives the car itself.
const LATE_TICKS: u32 = 45;
/// After this long with no inputs at all, a car coasts.
const SILENT_TICKS: u32 = 120;
/// After the winner crosses the line, everyone else has this long.
const AFTER_WINNER: u32 = 30 * HZ;
const LOOP: Duration = Duration::from_millis(50);

pub const BOT_SKILL: &[(&str, f64)] = &[("easy", 0.25), ("normal", 0.6), ("hard", 0.92)];

pub fn skill_of(level: &str) -> f64 {
    BOT_SKILL.iter().find(|(l, _)| *l == level).map_or(0.6, |s| s.1)
}

struct Racer {
    seat: Seat,
    slot: usize,
    car: Car,
    bot: Option<Bot>,
    inputs: Vec<u8>,
    /// ticks the car has been stepped through
    steps: u32,
    /// race tick the server last got an input from them
    heard: u32,
    connected: bool,
}

pub struct Room {
    pub id: String,
    track: Track,
    racers: Vec<Racer>,
    opened: Instant,
    /// when the countdown began
    lights: Option<Instant>,
    tick: u32,
    first_finish: Option<u32>,
    done: bool,
    pub tx: broadcast::Sender<Arc<String>>,
}

type Shared = Arc<Mutex<Room>>;

static ROOMS: LazyLock<std::sync::Mutex<HashMap<String, Shared>>> = LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn spec_of(s: &Seat) -> &'static ace::CarSpec {
    s.car.as_deref().and_then(ace::car).unwrap_or(&ace::CARS[0])
}

/// A race just went live: build the grid and start the clock loop.
pub async fn open(m: &MatchRow) -> Result<()> {
    if ROOMS.lock().unwrap().contains_key(&m.id) {
        return Ok(());
    }
    let track = Track::by_id(m.config["track"].as_str().unwrap_or("neon-harbor")).ok_or_else(|| Error::invalid("unknown track"))?;
    let seed: u64 = m.seed.parse().unwrap_or(1);
    let mut seats = seats_of(m);
    seats.sort_by_key(|s| s.seat);
    let racers = seats
        .into_iter()
        .enumerate()
        .map(|(i, seat)| {
            let spec = spec_of(&seat);
            let bot = seat.bot.as_deref().map(|l| Bot::new(skill_of(l), seed.wrapping_add(i as u64 * 7919)));
            Racer { car: Car::on_grid(&track, spec, i), slot: i, bot, inputs: vec![], steps: 0, heard: 0, connected: seat.account.is_none(), seat }
        })
        .collect();
    let (tx, _) = broadcast::channel(256);
    let room = Arc::new(Mutex::new(Room { id: m.id.clone(), track, racers, opened: Instant::now(), lights: None, tick: 0, first_finish: None, done: false, tx }));
    ROOMS.lock().unwrap().insert(m.id.clone(), room.clone());
    tokio::spawn(run(room));
    Ok(())
}

pub fn room(id: &str) -> Option<Shared> {
    ROOMS.lock().unwrap().get(id).cloned()
}

/// The live room, reopening it after a restart (the race starts again from the grid).
pub async fn room_or_open(id: &str) -> Result<Shared> {
    if let Some(r) = room(id) {
        return Ok(r);
    }
    let m = get_match(id).await?.filter(|m| m.game == "ace").ok_or_else(|| Error::not_found("No such race."))?;
    if m.status != "live" || m.mode == "bot" {
        return Err(Error::conflict("This race isn't running."));
    }
    // a race lost in a restart isn't run again from the grid (its stakes are returned by the sweep)
    if m.started_at.is_none_or(|t| chrono::Utc::now() - t > chrono::Duration::seconds(60)) {
        return Err(Error::conflict("This race was interrupted. Any stakes are returned."));
    }
    open(&m).await?;
    room(id).ok_or_else(|| Error::internal("room"))
}

fn racer_of(room: &Room, account: &str) -> Option<usize> {
    room.racers.iter().position(|r| r.seat.account.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(account)))
}

/// The start message a player gets when they connect.
pub async fn hello(id: &str, account: Option<&str>) -> Result<Value> {
    let shared = room_or_open(id).await?;
    let mut r = shared.lock().await;
    let me = account.and_then(|a| racer_of(&r, a));
    if let Some(i) = me {
        r.racers[i].connected = true;
    }
    Ok(json!({
        "t": "hello",
        "you": me,
        "track": ace::track_view(&r.track),
        "cars": r.racers.iter().map(|x| json!({ "slot": x.slot, "handle": x.seat.handle, "character": x.seat.character, "car": x.seat.car, "paint": x.seat.paint, "bot": x.seat.bot.is_some() })).collect::<Vec<_>>(),
        "tick": r.tick,
        "started": r.lights.is_some(),
        "inputs": me.map(|i| B64.encode(&r.racers[i].inputs)),
    }))
}

/// Inputs from a player: `from` is the tick of the first byte.
pub async fn inputs(id: &str, account: &str, from: usize, bytes: &[u8]) -> Result<()> {
    let shared = room(id).ok_or_else(|| Error::conflict("This race isn't running."))?;
    let mut r = shared.lock().await;
    let i = racer_of(&r, account).ok_or_else(|| Error::forbidden("You aren't in this race."))?;
    let now = r.tick;
    let racer = &mut r.racers[i];
    let have = racer.inputs.len();
    if from > have || bytes.is_empty() {
        return Ok(());
    }
    let new = &bytes[(have - from).min(bytes.len())..];
    // nothing from the future: a client can't run ahead of the race clock
    let room_for = (now as usize + 30).saturating_sub(have);
    racer.inputs.extend_from_slice(&new[..new.len().min(room_for)]);
    racer.heard = now;
    Ok(())
}

pub async fn disconnected(id: &str, account: &str) {
    if let Some(shared) = room(id) {
        let mut r = shared.lock().await;
        if let Some(i) = racer_of(&r, account) {
            r.racers[i].connected = false;
        }
    }
}

async fn run(shared: Shared) {
    let mut every = tokio::time::interval(LOOP);
    loop {
        every.tick().await;
        let (msg, over) = {
            let mut guard = shared.lock().await;
            let r = &mut *guard;
            if r.done {
                break;
            }
            // start once everyone is here, or after the gathering time
            if r.lights.is_none() {
                // everyone's here; or someone is and the others had their chance; never a race
                // that starts with nobody watching (unless it's been a minute)
                let someone = r.racers.iter().any(|x| x.bot.is_none() && x.connected);
                if r.racers.iter().all(|x| x.connected) || (someone && r.opened.elapsed() > GATHER) || r.opened.elapsed() > GATHER * 5 {
                    r.lights = Some(Instant::now());
                    let _ = r.tx.send(Arc::new(json!({ "t": "lights" }).to_string()));
                } else {
                    continue;
                }
            }
            let target = (r.lights.unwrap().elapsed().as_secs_f64() * HZ as f64) as u32;
            let mut resync = vec![];
            for (idx, x) in r.racers.iter_mut().enumerate() {
                let mut t = x.inputs.len() as u32;
                if let Some(bot) = x.bot.as_mut() {
                    while t < target {
                        let b = bot.drive(&r.track, &x.car, t);
                        x.inputs.push(b);
                        t += 1;
                    }
                } else if t + LATE_TICKS < target {
                    // late: hold the last input for a moment, then coast
                    let fill = if target.saturating_sub(x.heard) > SILENT_TICKS { ace::IDLE } else { x.inputs.last().copied().unwrap_or(ace::IDLE) };
                    let from = x.inputs.len();
                    while (x.inputs.len() as u32) + LATE_TICKS < target {
                        x.inputs.push(fill);
                    }
                    resync.push((idx, from));
                }
            }
            // step every car through the inputs it has, up to the clock
            let mut tick = r.tick;
            for x in r.racers.iter_mut() {
                let have = x.inputs.len() as u32;
                let step_to = have.min(target);
                while x.steps < step_to {
                    x.car.step(&r.track, Input::decode(x.inputs[x.steps as usize]), x.steps);
                    x.steps += 1;
                }
                tick = tick.max(x.steps);
            }
            r.tick = target.max(tick);
            for (idx, from) in resync {
                let x = &r.racers[idx];
                let _ = r.tx.send(Arc::new(json!({ "t": "resync", "slot": x.slot, "from": from, "b": B64.encode(&x.inputs[from..]) }).to_string()));
            }
            let race_tick = r.tick.saturating_sub(COUNTDOWN);
            if r.first_finish.is_none() {
                r.first_finish = r.racers.iter().filter_map(|x| x.car.finished).min();
            }
            let humans_done = r.racers.iter().filter(|x| x.bot.is_none()).all(|x| x.car.finished.is_some());
            let over = humans_done || r.first_finish.is_some_and(|f| race_tick > f + AFTER_WINNER) || race_tick > MAX_TICKS;
            let cars: Vec<Value> = r.racers.iter().map(|x| {
                let s = ace::snapshot(&r.track, &x.car);
                json!([round(s[0]), round(s[1]), round(s[2]), round3(s[3]), round(s[4]), round(s[5]), round3(s[6]), round3(s[7]), s[8], s[9], s[10], round(s[11]), x.car.finished, x.inputs.len()])
            }).collect();
            let msg = json!({ "t": "snap", "tick": r.tick, "cars": cars });
            if over {
                r.done = true;
            }
            (msg.to_string(), over)
        };
        let _ = shared.lock().await.tx.send(Arc::new(msg));
        if over {
            finish(shared.clone()).await;
            break;
        }
    }
}

fn round(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

async fn finish(shared: Shared) {
    let (id, runs, seats, track_id) = {
        let r = shared.lock().await;
        let runs: Vec<ace::Run> = r.racers.iter().map(|x| ace::Run { finished: x.car.finished, best_lap: x.car.best_lap, progress: x.car.progress(&r.track), laps: x.car.lap, wall_hits: x.car.wall_hits }).collect();
        let seats: Vec<(Seat, Vec<u8>)> = r.racers.iter().map(|x| (x.seat.clone(), x.inputs.clone())).collect();
        (r.id.clone(), runs, seats, r.track.def.id)
    };
    let order = ace::placings(&runs);
    let places: Vec<(usize, u32)> = order.iter().enumerate().map(|(place, &i)| (seats[i].0.seat, place as u32 + 1)).collect();
    let winner = ace::winner(&runs).map(|i| seats[i].0.seat);
    // no clear winner: everyone tied, and stakes go back
    let places: Vec<(usize, u32)> = if winner.is_some() { places } else { places.into_iter().map(|(s, _)| (s, 1)).collect() };
    let result = json!({
        "track": track_id,
        "order": order.iter().map(|&i| json!({ "seat": seats[i].0.seat, "handle": seats[i].0.handle, "finished": runs[i].finished, "bestLap": runs[i].best_lap, "progress": round(runs[i].progress) })).collect::<Vec<_>>(),
    });
    for (i, (seat, inputs)) in seats.iter().enumerate() {
        if let (Some(a), Some(t)) = (&seat.account, runs[i].finished) {
            let _ = save_time(a, track_id, seat.car.as_deref().unwrap_or("aurelia-gt"), t, runs[i].best_lap, inputs).await;
        }
    }
    let _ = shared.lock().await.tx.send(Arc::new(json!({ "t": "result", "result": result }).to_string()));
    if let Err(e) = finish_match(&id, &places, winner, result).await {
        eprintln!("[arena] finish {id}: {}", e.message);
    }
    tokio::time::sleep(Duration::from_secs(30)).await;
    ROOMS.lock().unwrap().remove(&id);
}

async fn save_time(account: &str, track: &str, car: &str, ticks: u32, best_lap: Option<u32>, inputs: &[u8]) -> Result<()> {
    sqlx::query("insert into ace_times (account_id, track, car, ticks, best_lap, inputs) values ($1, $2, $3, $4, $5, $6)")
        .bind(account)
        .bind(track)
        .bind(car)
        .bind(ticks as i32)
        .bind(best_lap.map(|b| b as i32))
        .bind(inputs)
        .execute(db())
        .await?;
    Ok(())
}

/// Fastest times on a track, one per player.
pub async fn times(track: &str, limit: i64) -> Result<Vec<Value>> {
    let rows: Vec<(String, String, i32, Option<i32>, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "select distinct on (t.account_id) p.handle, t.car, t.ticks, t.best_lap, p.character, t.created_at from ace_times t join arena_players p on p.account_id = t.account_id
         where t.track = $1 order by t.account_id, t.ticks asc",
    )
    .bind(track)
    .fetch_all(db())
    .await?;
    let mut rows = rows;
    rows.sort_by_key(|r| r.2);
    rows.truncate(limit.clamp(1, 100) as usize);
    Ok(rows.into_iter().enumerate().map(|(i, (handle, car, ticks, best, character, at))| json!({ "place": i + 1, "handle": handle, "car": car, "seconds": ticks as f64 / HZ as f64, "bestLap": best.map(|b| b as f64 / HZ as f64), "character": character, "at": at })).collect())
}

// ---------- Solo races ----------

/// Start a race against bots: the server picks the grid and the bots' seeds.
pub async fn solo_start(account: &str, track: &str, car: &str, paint: Option<&str>, bots: usize, level: &str) -> Result<MatchRow> {
    let p = super::require_player(account).await?;
    let t = ace::track_def(track).ok_or_else(|| Error::invalid("Pick a track."))?;
    let spec = ace::car(car).ok_or_else(|| Error::invalid("Pick a car."))?;
    let bots = bots.clamp(1, 7);
    let level = if BOT_SKILL.iter().any(|(l, _)| *l == level) { level } else { "normal" };
    let (_, _, _) = (t, spec, ());
    let mut seed_b = [0u8; 8];
    rand::fill(&mut seed_b);
    let seed = u64::from_le_bytes(seed_b);
    // the player starts mid-grid
    let me_slot = bots / 2;
    let cast = super::rules::cast::CAST;
    let mut seats = vec![];
    let mut used = vec![p.character.as_str()];
    let mut ci = (seed % cast.len() as u64) as usize;
    let mut bot_i = 0;
    for slot in 0..=bots {
        if slot == me_slot {
            seats.push(Seat { seat: slot, account: Some(p.account_id.clone()), handle: p.handle.clone(), character: p.character.clone(), car: Some(car.into()), paint: Some(paint.unwrap_or(&p.paint).into()), leader: None, deck: None, bot: None, funded: false });
            continue;
        }
        while used.contains(&cast[ci % cast.len()].id) && used.len() < cast.len() {
            ci += 1;
        }
        let c = &cast[ci % cast.len()];
        used.push(c.id);
        let paints = ["#e8eef5", "#0b0d10", "#7cc4ff", "#c9ced6", "#3a4150", "#ffffff", "#9fb3c8"];
        seats.push(Seat { seat: slot, account: None, handle: c.name.into(), character: c.id.into(), car: Some(c.car.into()), paint: Some(paints[(bot_i + seed as usize) % paints.len()].into()), leader: None, deck: None, bot: Some(level.into()), funded: false });
        bot_i += 1;
    }
    let config = json!({ "track": track, "slot": me_slot, "botSeed": seed.to_string(), "level": level });
    let (m, _) = super::insert_match(super::NewMatch { game: "ace", mode: "bot", status: "live", seats: seats.len(), players: seats, config, stake: None, join_by: None, created_by: &p.account_id }).await?;
    Ok(m)
}

/// The seed each bot drives with in a solo race.
pub fn solo_bot_seed(m: &MatchRow, slot: usize) -> u64 {
    m.config["botSeed"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(1).wrapping_add(slot as u64 * 7919)
}

/// What the browser needs to run a solo race.
pub fn solo_setup(m: &MatchRow) -> Value {
    let level = m.config["level"].as_str().unwrap_or("normal");
    let mut seats = seats_of(m);
    seats.sort_by_key(|s| s.seat);
    json!({
        "id": m.id,
        "track": m.config["track"],
        "you": m.config["slot"],
        "cars": seats.iter().map(|s| json!({
            "slot": s.seat, "car": s.car, "paint": s.paint, "handle": s.handle, "character": s.character,
            "bot": s.bot.as_ref().map(|_| json!({ "skill": skill_of(level), "seed": solo_bot_seed(m, s.seat) })),
        })).collect::<Vec<_>>(),
    })
}

/// The player crossed the line (or gave up): replay their car and the bots, and place them.
pub async fn solo_finish(id: &str, account: &str, inputs: &[u8]) -> Result<Value> {
    let m = get_match(id).await?.filter(|m| m.game == "ace" && m.mode == "bot").ok_or_else(|| Error::not_found("No such race."))?;
    if m.status != "live" {
        return Ok(json!({ "match": super::match_view(&m), "result": m.result }));
    }
    let seats = {
        let mut s = seats_of(&m);
        s.sort_by_key(|x| x.seat);
        s
    };
    let me = seats.iter().find(|s| s.account.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(account))).ok_or_else(|| Error::forbidden("This isn't your race."))?.clone();
    let track = Track::by_id(m.config["track"].as_str().unwrap_or("")).ok_or_else(|| Error::internal("track"))?;
    if inputs.len() > (COUNTDOWN + MAX_TICKS) as usize {
        return Err(Error::invalid("That race is too long."));
    }
    // a race can't be finished faster than it can be driven
    let elapsed = m.started_at.map_or(0.0, |t| (chrono::Utc::now() - t).num_milliseconds() as f64 / 1000.0);
    if (inputs.len() as f64 / HZ as f64) > elapsed + 5.0 {
        return Err(Error::invalid("That race was sent before it could have been driven."));
    }
    let level = m.config["level"].as_str().unwrap_or("normal");
    let mut runs = vec![];
    for s in &seats {
        let spec = spec_of(s);
        let run = if s.seat == me.seat {
            ace::replay(&track, spec, s.seat, inputs)
        } else {
            let ticks = inputs.len().max(COUNTDOWN as usize + 60) as u32 + AFTER_WINNER;
            ace::bot_run(&track, spec, s.seat, skill_of(level), solo_bot_seed(&m, s.seat), ticks).0
        };
        runs.push(run);
    }
    let order = ace::placings(&runs);
    let places: Vec<(usize, u32)> = order.iter().enumerate().map(|(place, &i)| (seats[i].seat, place as u32 + 1)).collect();
    let winner = order.first().map(|&i| seats[i].seat);
    let mine = &runs[me.seat];
    let result = json!({
        "track": track.def.id,
        "order": order.iter().map(|&i| json!({ "seat": seats[i].seat, "handle": seats[i].handle, "finished": runs[i].finished, "bestLap": runs[i].best_lap, "progress": round(runs[i].progress) })).collect::<Vec<_>>(),
        "you": { "finished": mine.finished, "bestLap": mine.best_lap, "place": places.iter().find(|p| p.0 == me.seat).map(|p| p.1) },
    });
    if let Some(t) = mine.finished {
        save_time(account, track.def.id, me.car.as_deref().unwrap_or("aurelia-gt"), t, mine.best_lap, inputs).await?;
    }
    let m = finish_match(id, &places, winner, result.clone()).await?;
    Ok(json!({ "match": super::match_view(&m), "result": result }))
}

pub async fn subscribe(id: &str) -> Result<broadcast::Receiver<Arc<String>>> {
    Ok(room_or_open(id).await?.lock().await.tx.subscribe())
}
