//! Kizuna bots: each step they try every legal action on a copy of the game, score the result, and
//! take the best one until ending the turn is best. Harder bots look one action further ahead and
//! make fewer mistakes.

use super::cards::kw;
use super::{Action, State, Unit, BURST_COST, LEADER_HP};
use crate::rng::Rng;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Easy,
    Normal,
    Hard,
}

impl Level {
    pub fn parse(s: &str) -> Level {
        match s {
            "easy" => Level::Easy,
            "hard" => Level::Hard,
            _ => Level::Normal,
        }
    }
}

fn unit_value(u: &Unit) -> f64 {
    let mut v = u.atk as f64 * 1.3 + u.hp as f64;
    if u.has(kw::GUARD) {
        v += 1.0 + u.hp as f64 * 0.2;
    }
    if u.has(kw::SHIELD) {
        v += u.atk as f64 * 0.6 + 1.0;
    }
    if u.has(kw::PIERCE) {
        v += 0.6;
    }
    if u.has(kw::TWIN) {
        v += u.atk as f64 * 0.8;
    }
    if u.has(kw::STEALTH) {
        v += 0.8;
    }
    if u.has(kw::DRAIN) {
        v += u.atk as f64 * 0.4;
    }
    if u.frozen > 0 {
        v -= u.atk as f64 * 0.7;
    }
    v
}

/// How good the game is for `p` (higher is better).
pub fn score(s: &State, p: u8) -> f64 {
    if s.over {
        return match s.winner {
            Some(w) if w == p => 10_000.0,
            Some(_) => -10_000.0,
            None => 0.0,
        };
    }
    let me = &s.sides[p as usize];
    let them = &s.sides[1 - p as usize];
    let hp = |h: i32| {
        // health matters more the lower it gets
        let h = h.max(0) as f64;
        h * 1.2 + if h < 10.0 { (10.0 - h) * -1.5 } else { 0.0 }
    };
    let board = |side: &super::Side| side.board.iter().map(unit_value).sum::<f64>();
    let lethal_threat = {
        let their_atk: i32 = them.board.iter().map(|u| u.atk * if u.has(kw::TWIN) { 2 } else { 1 }).sum();
        if their_atk >= me.hp { -25.0 } else { 0.0 }
    };
    let burst = |side: &super::Side| if side.burst_used { 0.0 } else { side.burst as f64 / BURST_COST as f64 * 4.0 };
    hp(me.hp) - hp(them.hp) + board(me) * 1.1 - board(them) * 1.15 + me.hand.len() as f64 * 0.9 - them.hand.len() as f64 * 0.6 + burst(me) - burst(them) + lethal_threat
        - (LEADER_HP - me.hp).max(0) as f64 * 0.0
}

fn best_next(s: &State, p: u8, depth: u8) -> (f64, Option<Action>) {
    let mut best = (score(s, p), None);
    let actions = s.legal(p);
    for a in actions.into_iter().filter(|a| !matches!(a, Action::EndTurn | Action::Concede)) {
        let mut c = s.clone();
        if c.act(p, &a).is_err() {
            continue;
        }
        let v = if depth > 1 && !c.over && c.active == p { best_next(&c, p, depth - 1).0.max(score(&c, p)) } else { score(&c, p) };
        if v > best.0 + 1e-6 {
            best = (v, Some(a));
        }
    }
    best
}

/// The bot's next action.
pub fn choose(s: &State, p: u8, level: Level, rng: &mut Rng) -> Action {
    if s.over || s.active != p {
        return Action::EndTurn;
    }
    let depth = match level {
        Level::Hard => 2,
        _ => 1,
    };
    // Easy bots sometimes just play something reasonable, or pass.
    if level == Level::Easy && rng.unit() < 0.25 {
        let options: Vec<Action> = s.legal(p).into_iter().filter(|a| !matches!(a, Action::Concede)).collect();
        return options[rng.below(options.len())].clone();
    }
    match best_next(s, p, depth) {
        (_, Some(a)) => a,
        _ => Action::EndTurn,
    }
}

/// Play the bot's whole turn: the actions it took, in order.
pub fn play_turn(s: &mut State, p: u8, level: Level, rng: &mut Rng) -> Vec<Action> {
    let mut taken = vec![];
    for _ in 0..40 {
        if s.over || s.active != p {
            break;
        }
        let a = choose(s, p, level, rng);
        let end = matches!(a, Action::EndTurn);
        if s.act(p, &a).is_err() {
            let _ = s.act(p, &Action::EndTurn);
            taken.push(Action::EndTurn);
            break;
        }
        taken.push(a);
        if end {
            break;
        }
    }
    if !s.over && s.active == p {
        let _ = s.act(p, &Action::EndTurn);
        taken.push(Action::EndTurn);
    }
    taken
}
