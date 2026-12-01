//! Lobbies: open a match, fill its seats (people, or bots for free races), and start it. Staked
//! lobbies wait for every stake to reach the contract (see [`super::stakes`]).

use serde_json::{json, Value};

use super::{
    cancel_match, get_match, insert_match, kizuna, match_view, require_player, rules, seats_of, set_players, set_status, stakes, MatchRow, NewMatch, Player, Seat, FUNDING_MINUTES, PAINT,
    STAKES_USD,
};
use crate::db::db;
use crate::error::{Error, Result};

/// What a player brings to a seat.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeatConfig {
    pub car: Option<String>,
    pub paint: Option<String>,
    pub leader: Option<String>,
    pub deck_id: Option<String>,
}

pub struct LobbyOptions<'a> {
    pub game: &'a str,
    pub seats: usize,
    pub stake_usd: Option<u32>,
    pub token: Option<&'a str>,
    pub private: bool,
    pub quick: bool,
    pub track: Option<&'a str>,
}

async fn seat_for(game: &str, p: &Player, seat: usize, cfg: &SeatConfig) -> Result<Seat> {
    let mut s = Seat { seat, account: Some(p.account_id.clone()), handle: p.handle.clone(), character: p.character.clone(), car: None, paint: None, leader: None, deck: None, bot: None, funded: false };
    if game == "ace" {
        let car = cfg.car.clone().unwrap_or_else(|| p.car.clone());
        rules::ace::car(&car).ok_or_else(|| Error::invalid("Pick a car from the garage."))?;
        s.car = Some(car);
        s.paint = Some(cfg.paint.clone().filter(|c| PAINT.is_match(c)).unwrap_or_else(|| p.paint.clone()));
    } else if game == "tcg" {
        s.deck = Some(super::tcg::deck_for(&p.account_id, cfg.deck_id.as_deref()).await?);
    } else {
        let leader = cfg.leader.clone().unwrap_or_else(|| p.character.clone());
        s.deck = Some(kizuna::deck_for(&p.account_id, &leader, cfg.deck_id.as_deref()).await?);
        s.character = leader.clone();
        s.leader = Some(leader);
    }
    Ok(s)
}

fn bot_seat(game: &str, seat: usize, seed: u64, taken: &[String]) -> Seat {
    let cast = rules::cast::CAST;
    let free: Vec<&rules::cast::Character> = cast.iter().filter(|c| !taken.contains(&c.id.to_string())).collect();
    let pool: Vec<&rules::cast::Character> = if free.is_empty() { cast.iter().collect() } else { free };
    let c = pool[(seed as usize).wrapping_add(seat * 5) % pool.len()];
    let paints = ["#e8eef5", "#0b0d10", "#7cc4ff", "#c9ced6", "#3a4150", "#ffffff"];
    Seat {
        seat,
        account: None,
        handle: c.name.into(),
        character: c.id.into(),
        car: (game == "ace").then(|| c.car.to_string()),
        paint: (game == "ace").then(|| paints[seat % paints.len()].to_string()),
        leader: (game == "kizuna").then(|| c.id.to_string()),
        deck: None,
        bot: Some("normal".into()),
        funded: false,
    }
}

/// The lobby as the person sees it, and for stakes the calls that pay theirs in.
async fn lobby_reply(m: &MatchRow, account: &str) -> Result<Value> {
    let mut v = match_view(m);
    let me = seats_of(m).into_iter().find(|s| s.account.as_deref() == Some(account));
    if let (Some(me), true) = (&me, m.token.is_some()) {
        if !me.funded && matches!(m.status.as_str(), "waiting" | "funding") {
            v["calls"] = serde_json::to_value(stakes::join_calls(m, account)?)?;
        }
    }
    v["yourSeat"] = json!(me.map(|s| s.seat));
    Ok(v)
}

pub async fn create_lobby(account: &str, o: LobbyOptions<'_>, cfg: &SeatConfig) -> Result<Value> {
    super::game_ok(o.game)?;
    let p = require_player(account).await?;
    let seats = if o.game != "ace" { 2 } else { o.seats.clamp(2, 6) };
    let stake = match o.stake_usd {
        Some(_) if o.game == "tcg" => return Err(Error::invalid("Orvyn TCG is always free.")),
        Some(usd) => {
            if !stakes::enabled() {
                return Err(Error::unavailable("Staked matches aren't open yet."));
            }
            if !STAKES_USD.contains(&usd) {
                return Err(Error::invalid(format!("Stakes are {} dollars.", STAKES_USD.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(", "))));
            }
            let token = stakes::token_address(o.token.unwrap_or("usdt")).ok_or_else(|| Error::invalid("Stake in USDT or USDC."))?;
            Some((token.to_lowercase(), stakes::usd_to_units(usd)))
        }
        None => None,
    };
    let track = (o.game == "ace").then(|| o.track.unwrap_or("neon-harbor"));
    if let Some(t) = track {
        rules::ace::track_def(t).ok_or_else(|| Error::invalid("Pick a track."))?;
    }
    let me = seat_for(o.game, &p, 0, cfg).await?;
    let config = json!({ "track": track, "private": o.private, "quick": o.quick, "host": p.account_id });
    let join_by = stake.as_ref().map(|_| chrono::Utc::now() + chrono::Duration::minutes(FUNDING_MINUTES + 5));
    let (m, _) = insert_match(NewMatch { game: o.game, mode: "pvp", status: "waiting", seats, players: vec![me], config, stake, join_by, created_by: &p.account_id }).await?;
    lobby_reply(&m, &p.account_id).await
}

pub async fn join_lobby(id: &str, account: &str, cfg: &SeatConfig) -> Result<Value> {
    let p = require_player(account).await?;
    let _seats = super::SEATS.lock().await;
    let m = get_match(id).await?.ok_or_else(|| Error::not_found("That lobby is gone."))?;
    let mut seats = seats_of(&m);
    if seats.iter().any(|s| s.account.as_deref() == Some(p.account_id.as_str())) {
        return lobby_reply(&m, &p.account_id).await;
    }
    if m.status != "waiting" {
        return Err(Error::conflict("That match has already started."));
    }
    if seats.len() >= m.seats as usize {
        return Err(Error::conflict("That lobby is full."));
    }
    let free = (0..m.seats as usize).find(|i| !seats.iter().any(|s| s.seat == *i)).unwrap_or(seats.len());
    seats.push(seat_for(&m.game, &p, free, cfg).await?);
    let full = seats.len() == m.seats as usize;
    let mut m = set_players(id, &seats).await?;
    if full {
        m = if m.token.is_some() { set_status(id, "funding").await? } else { begin(id).await? };
    }
    lobby_reply(&m, &p.account_id).await
}

/// A free lobby is full (or its host started it): go live.
async fn begin(id: &str) -> Result<MatchRow> {
    let m = set_status(id, "live").await?;
    super::start_live(&m).await?;
    Ok(m)
}

pub async fn leave_lobby(id: &str, account: &str) -> Result<()> {
    let _seats = super::SEATS.lock().await;
    let m = get_match(id).await?.ok_or_else(|| Error::not_found("That lobby is gone."))?;
    let mut seats = seats_of(&m);
    let Some(me) = seats.iter().find(|s| s.account.as_deref() == Some(account)).cloned() else { return Ok(()) };
    match m.status.as_str() {
        "waiting" | "funding" if !me.funded => {
            seats.retain(|s| s.account.as_deref() != Some(account));
            if seats.iter().all(|s| s.account.is_none()) {
                cancel_match(id, "Everyone left.").await?;
            } else {
                set_players(id, &seats).await?;
                if m.status == "funding" {
                    set_status(id, "waiting").await?;
                }
            }
            Ok(())
        }
        "waiting" | "funding" => Err(Error::conflict("Your stake is in. If the match doesn't start in time, every stake is returned.")),
        "live" if m.game == "tcg" => super::tcg::concede(id, account).await,
        "live" if m.game == "kizuna" => {
            kizuna::act(id, account, rules::kizuna::Action::Concede).await?;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The host starts a free race early, filling empty seats with bots.
pub async fn start_lobby(id: &str, account: &str) -> Result<Value> {
    let _seats = super::SEATS.lock().await;
    let m = get_match(id).await?.ok_or_else(|| Error::not_found("That lobby is gone."))?;
    if m.config["host"].as_str() != Some(account) {
        return Err(Error::forbidden("Only the host can start."));
    }
    if m.status != "waiting" || m.token.is_some() || m.game != "ace" {
        return Err(Error::conflict("This lobby can't be started now."));
    }
    let m = fill_with_bots(&m).await?;
    let m = begin(&m.id).await?;
    lobby_reply(&m, account).await
}

async fn fill_with_bots(m: &MatchRow) -> Result<MatchRow> {
    let mut seats = seats_of(m);
    let seed: u64 = m.seed.parse().unwrap_or(7);
    for i in 0..m.seats as usize {
        if !seats.iter().any(|s| s.seat == i) {
            let taken: Vec<String> = seats.iter().map(|s| s.character.clone()).collect();
            seats.push(bot_seat(&m.game, i, seed, &taken));
        }
    }
    set_players(&m.id, &seats).await
}

/// Open public lobbies for a game: staked first.
pub async fn lobbies(game: &str) -> Result<Vec<Value>> {
    super::game_ok(game)?;
    let rows: Vec<MatchRow> = sqlx::query_as(
        "select * from arena_matches where game = $1 and status = 'waiting' and coalesce((config->>'private')::boolean, false) = false and coalesce((config->>'quick')::boolean, false) = false
         order by token is null, created_at desc limit 50",
    )
    .bind(game)
    .fetch_all(db())
    .await?;
    Ok(rows.iter().map(match_view).collect())
}

/// Play someone now: join an open quick lobby, or open one (Ace fills up with bots if nobody comes).
pub async fn quick(account: &str, game: &str, cfg: &SeatConfig) -> Result<Value> {
    // one at a time: two people looking at the same moment find each other
    static FINDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    super::game_ok(game)?;
    let _finding = FINDING.lock().await;
    let p = require_player(account).await?;
    let open: Vec<MatchRow> = sqlx::query_as(
        "select * from arena_matches where game = $1 and status = 'waiting' and token is null and coalesce((config->>'quick')::boolean, false) and created_by <> $2
         and (game <> 'tcg' or created_at > now() - interval '90 seconds') order by created_at limit 5",
    )
    .bind(game)
    .bind(&p.account_id)
    .fetch_all(db())
    .await?;
    for m in open {
        if let Ok(v) = join_lobby(&m.id, &p.account_id, cfg).await {
            return Ok(v);
        }
    }
    let mine: Option<MatchRow> = sqlx::query_as(
        "select * from arena_matches where game = $1 and status = 'waiting' and token is null and coalesce((config->>'quick')::boolean, false) and created_by = $2
         and (game <> 'tcg' or created_at > now() - interval '90 seconds') order by created_at desc limit 1",
    )
    .bind(game)
    .bind(&p.account_id)
    .fetch_optional(db())
    .await?;
    if let Some(m) = mine {
        return lobby_reply(&m, &p.account_id).await;
    }
    let tracks = rules::ace::TRACKS;
    let mut b = [0u8; 1];
    rand::fill(&mut b);
    let o = LobbyOptions { game, seats: if game == "ace" { 4 } else { 2 }, stake_usd: None, token: None, private: false, quick: true, track: Some(tracks[b[0] as usize % tracks.len()].id) };
    create_lobby(account, o, cfg).await
}

/// Close a free lobby that's still waiting.
pub async fn expire(id: &str, why: &str) -> Result<()> {
    let _seats = super::SEATS.lock().await;
    let m = get_match(id).await?.ok_or_else(|| Error::not_found("No such match."))?;
    // a bot match left unfinished is closed the same way
    if m.token.is_none() && (m.status == "waiting" || m.mode == "bot") {
        cancel_match(id, why).await?;
    }
    Ok(())
}

/// Quick Ace lobbies start with bots after 20 seconds.
pub async fn sweep_quick() -> Result<()> {
    let _seats = super::SEATS.lock().await;
    let due: Vec<MatchRow> = sqlx::query_as(
        "select * from arena_matches where game = 'ace' and status = 'waiting' and token is null and coalesce((config->>'quick')::boolean, false) and created_at < now() - interval '20 seconds'",
    )
    .fetch_all(db())
    .await?;
    for m in due {
        let m = fill_with_bots(&m).await?;
        begin(&m.id).await?;
    }
    Ok(())
}

/// A match as `account` sees it, with the calls to pay their stake if they still need to.
pub async fn match_for(id: &str, account: Option<&str>) -> Result<Value> {
    let m = get_match(id).await?.ok_or_else(|| Error::not_found("No such match."))?;
    match account {
        Some(a) => lobby_reply(&m, a).await,
        None => Ok(match_view(&m)),
    }
}
