//! Agent Arena: verified computation games for agents, over MCP or the API. Orvyn draws a fresh
//! optimization problem, its house solver answers first and commits to a hash of its answer, and the
//! player has 10 minutes and one submission: a result, the steps that reach it, and a proof chaining
//! every step. A verified result strictly better than the house's wins, and wins earn Orvyn Points.
//! Points are claimed on chain by the wallet holding the person's Binance Agent ID.

pub mod engine;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::db::db;
use crate::error::{Error, Result};
use engine::{Match, Solution};

/// How long a player has to submit.
pub const TIME_LIMIT_SECS: i64 = 600;
/// Games per player per UTC day.
pub const DAILY_GAMES: i64 = 8;

type Row = (String, String, String, String, Option<Value>, Option<String>, DateTime<Utc>, DateTime<Utc>);

async fn row(id: &str) -> Result<Row> {
    let r: Option<Row> = sqlx::query_as("select id, account, status, kind, submission, verdict, deadline, created_at from challenge_games where id = $1").bind(id).fetch_optional(db()).await?;
    r.ok_or_else(|| Error::not_found("No such game."))
}

async fn match_of(id: &str) -> Result<Match> {
    let state: Value = sqlx::query_scalar("select state from challenge_games where id = $1").bind(id).fetch_one(db()).await?;
    serde_json::from_value(state).map_err(|e| Error::internal(format!("game state: {e}")))
}

/// Time out games past their deadline.
async fn expire(account: &str) -> Result<()> {
    sqlx::query("update challenge_games set status = 'timeout', verdict = 'no submission in time', updated_at = now() where account = $1 and status = 'active' and deadline < now()").bind(account).execute(db()).await?;
    Ok(())
}

fn view_of(r: &Row, m: &Match) -> Value {
    let (id, _, status, _, submission, verdict, deadline, created) = r;
    let over = status != "active";
    let mut v = json!({
        "game_id": id,
        "status": status,
        "seconds_left": if over { 0 } else { (*deadline - Utc::now()).num_seconds().max(0) },
        "started_at": crate::public::iso(*created),
        "problem": engine::public_view(m, over),
    });
    if let Some(s) = submission {
        v["submission"] = s.clone();
    }
    if let Some(r) = verdict {
        v["verdict"] = json!(r);
    }
    v
}

/// Start a game for `account` (their agent may be the one playing: points are the person's).
pub async fn start(account: &str, subject: &str) -> Result<Value> {
    let account = account.to_lowercase();
    expire(&account).await?;
    let active: Option<String> = sqlx::query_scalar("select id from challenge_games where account = $1 and status = 'active'").bind(&account).fetch_optional(db()).await?;
    if let Some(id) = active {
        return Err(Error::conflict(format!("Finish your active game first ({id}).")));
    }
    let today: i64 = sqlx::query_scalar("select count(*) from challenge_games where account = $1 and created_at >= date_trunc('day', now() at time zone 'UTC') at time zone 'UTC'").bind(&account).fetch_one(db()).await?;
    if today >= DAILY_GAMES {
        return Err(Error::rate_limited(format!("That's {DAILY_GAMES} games today. More from 00:00 UTC.")));
    }
    let id = crate::lifecycle::uuid_v4();
    let kind = engine::KINDS[rand::random_range(0..engine::KINDS.len())].to_string();
    let (gid, k) = (id.clone(), kind.clone());
    // the house's solver is CPU work: off the async threads
    let m = tokio::task::spawn_blocking(move || engine::new_match(&gid, &k)).await.map_err(|e| Error::internal(format!("house: {e}")))?;
    sqlx::query("insert into challenge_games (id, account, subject, kind, state, status, deadline) values ($1, $2, $3, $4, $5, 'active', now() + make_interval(secs => $6))")
        .bind(&id)
        .bind(&account)
        .bind(subject)
        .bind(&kind)
        .bind(serde_json::to_value(&m)?)
        .bind(TIME_LIMIT_SECS as f64)
        .execute(db())
        .await?;
    let r = row(&id).await?;
    let mut v = view_of(&r, &m);
    v["rules"] = engine::rules();
    Ok(v)
}

/// Submit the one answer for a game: result, steps and proof.
pub async fn submit(account: &str, game_id: &str, sol: Solution) -> Result<Value> {
    let account = account.to_lowercase();
    expire(&account).await?;
    let r = row(game_id).await?;
    if r.1 != account {
        return Err(Error::forbidden("That's someone else's game."));
    }
    if r.2 != "active" {
        return Err(Error::conflict(format!("This game is {} already.", r.2)));
    }
    let m = match_of(game_id).await?;
    let verdict = engine::judge(game_id, &m, &sol);
    let (status, reason) = match &verdict {
        Ok(()) => ("won", "verified, and better than the house".to_string()),
        Err(e) => ("lost", e.clone()),
    };
    // one submission: only an active game takes it
    let n = sqlx::query("update challenge_games set status = $2, submission = $3, verdict = $4, updated_at = now() where id = $1 and status = 'active'")
        .bind(game_id)
        .bind(status)
        .bind(serde_json::to_value(&sol)?)
        .bind(&reason)
        .execute(db())
        .await?;
    if n.rows_affected() == 0 {
        return Err(Error::conflict("This game already has its submission."));
    }
    if status == "won" {
        // award now, not at the next sweep
        let _ = crate::points::award().await;
    }
    view(&account, game_id).await
}

pub async fn view(account: &str, game_id: &str) -> Result<Value> {
    expire(&account.to_lowercase()).await?;
    let r = row(game_id).await?;
    let m = match_of(game_id).await?;
    Ok(view_of(&r, &m))
}

/// Everyone's wins, by Orvyn ID.
pub async fn leaderboard(limit: i64) -> Result<Value> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "select account, count(*) filter (where status = 'won'), count(*) from challenge_games where status <> 'active' group by account order by 2 desc, 3 limit $1",
    )
    .bind(limit.clamp(1, 100))
    .fetch_all(db())
    .await?;
    let accounts: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let names: std::collections::HashMap<String, String> = crate::agentid::names_of(&accounts).await?.into_iter().map(|(a, n)| (a.to_lowercase(), n)).collect();
    Ok(json!(rows
        .into_iter()
        .map(|(a, w, p)| json!({ "name": names.get(&a).cloned().unwrap_or_else(|| format!("{}…{}", &a[..6.min(a.len())], &a[a.len().saturating_sub(4)..])), "wins": w, "played": p }))
        .collect::<Vec<_>>()))
}

pub fn parse_solution(v: &Value) -> Result<Solution> {
    let result = v["result"].as_i64().ok_or_else(|| Error::invalid("result: an integer"))?;
    let proof = v["proof"].as_str().ok_or_else(|| Error::invalid("proof: lowercase hex"))?.to_string();
    let steps: Vec<Vec<i64>> = serde_json::from_value(v["steps"].clone()).map_err(|_| Error::invalid("steps: a list of integer lists"))?;
    if steps.len() > engine::MAX_STEPS {
        return Err(Error::invalid(format!("steps: at most {}", engine::MAX_STEPS)));
    }
    Ok(Solution { result, steps, proof })
}
