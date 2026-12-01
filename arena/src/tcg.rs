//! Orvyn TCG: two players compete for the Grid, five nodes worth 1, 2, 3, 2 and 1 signal.
//!
//! - Agents and drones are placed on nodes (three a side on each). Power is strength and health:
//!   at 0 a unit is gone. Drones can also move one node a turn. Protocols act once on a node.
//! - Each turn gives as much energy as the round number, and a card.
//! - After both turns of a round, whoever has more power on a node scores it. The player ahead once
//!   somebody reaches 25 signal wins, or the player ahead after round 8.
//! - Who goes first swaps every round (A B, B A, …), so nobody always has the last word.
//!
//! Every choice is a card or a unit and a node. Only the shuffle and who starts are random, from the
//! match's seed, so a match replays exactly from its seed and actions.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::rng::Rng;

pub const NODES: [i32; 5] = [1, 2, 3, 2, 1];
pub const PER_NODE: usize = 3;
pub const TARGET: i32 = 25;
pub const ROUNDS: u32 = 8;
pub const DECK_SIZE: usize = 20;
pub const MAX_COPIES: u32 = 2;
const START_HAND: usize = 4;
const MAX_HAND: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Agent,
    Drone,
    Protocol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Rarity {
    Common,
    Rare,
    Epic,
    Legendary,
}

#[derive(Debug, Clone, Copy)]
pub enum Fx {
    /// your other units on the node
    Allies(i32),
    /// your units on the nodes next to it
    Adjacent(i32),
    /// enemy units on the node
    Enemies(i32),
    /// the strongest enemy on the node
    Strongest(i32),
    /// this unit, if the enemy is ahead on the node
    Behind(i32),
    /// this unit, if it's your only one on the node
    Alone(i32),
    Draw(u8),
    /// energy next turn
    Charge(i32),
    /// the strongest enemy on the node moves one node outward, if there's room
    Push,
}

#[derive(Debug, Clone, Copy)]
pub struct Card {
    pub id: &'static str,
    pub name: &'static str,
    pub kind: Kind,
    pub rarity: Rarity,
    pub cost: i32,
    pub power: i32,
    /// power gained after each round you hold the node
    pub growth: i32,
    pub fx: &'static [Fx],
    pub text: &'static str,
    pub art: &'static str,
}

use Fx::*;
use Kind::*;
use Rarity::*;

#[allow(clippy::too_many_arguments)]
const fn c(id: &'static str, name: &'static str, kind: Kind, rarity: Rarity, cost: i32, power: i32, growth: i32, fx: &'static [Fx], text: &'static str, art: &'static str) -> Card {
    Card { id, name, kind, rarity, cost, power, growth, fx, text, art }
}

pub const CARDS: &[Card] = &[
    c("patch", "Patch", Agent, Common, 1, 2, 0, &[], "", "a small friendly repair robot with a toolbelt"),
    c("scout-wing", "Scout Wing", Drone, Common, 1, 1, 0, &[], "", "a tiny fast quadcopter scout drone"),
    c("courier", "Courier", Agent, Common, 2, 3, 0, &[], "", "a young courier in a light-blue jacket sprinting over rooftops"),
    c("relay-runner", "Relay Runner", Agent, Common, 2, 2, 0, &[Draw(1)], "Draw 1.", "a messenger passing a glowing data baton"),
    c("sentry", "Sentry", Drone, Common, 2, 2, 0, &[Alone(2)], "+2 if it's your only unit here.", "a lone hovering security drone with one bright eye"),
    c("cargo-drone", "Cargo Drone", Drone, Common, 3, 4, 0, &[], "", "a sturdy cargo drone carrying a crate"),
    c("field-medic", "Field Medic", Agent, Common, 3, 2, 0, &[Allies(2)], "Your other units here get +2.", "a calm field medic with a holographic kit"),
    c("night-watch", "Night Watch", Agent, Common, 3, 3, 0, &[Behind(3)], "+3 if the enemy is ahead here.", "a cloaked guard watching a city at night"),
    c("line-engineer", "Line Engineer", Agent, Common, 4, 6, 0, &[], "", "an engineer on a transmission tower at dawn"),
    c("quick-fix", "Quick Fix", Protocol, Common, 1, 0, 0, &[Allies(1)], "Your units here get +1.", "hands closing a glowing circuit panel"),
    c("power-cell", "Power Cell", Protocol, Common, 1, 0, 0, &[Charge(2)], "+2 energy next turn.", "a bright light-blue energy cell in a dark room"),
    c("static-shock", "Static Shock", Protocol, Common, 2, 0, 0, &[Strongest(-3)], "The strongest enemy here gets -3.", "a burst of blue static electricity"),
    c("solar-farm", "Solar Farm", Agent, Rare, 3, 1, 2, &[], "+2 after each round you hold this node.", "a keeper tending a field of solar panels"),
    c("firewall", "Firewall", Agent, Rare, 4, 4, 1, &[Alone(1)], "+1 if it's your only unit here, and +1 after each round you hold this node.", "an armoured guardian holding a shield of light"),
    c("negotiator", "Negotiator", Agent, Rare, 4, 4, 0, &[Strongest(-2)], "The strongest enemy here gets -2.", "a sharp-suited negotiator with a confident smile"),
    c("archivist", "Archivist", Agent, Rare, 4, 3, 0, &[Draw(2)], "Draw 2.", "an archivist surrounded by floating glowing pages"),
    c("swarm-lead", "Swarm Lead", Drone, Rare, 4, 4, 0, &[Adjacent(1)], "Your units on nodes next to this get +1.", "a sleek lead drone guiding a swarm in formation"),
    c("heavy-hauler", "Heavy Hauler", Drone, Rare, 5, 8, 0, &[], "", "a massive hauler drone lifting a steel beam"),
    c("crosswind", "Crosswind", Protocol, Rare, 2, 0, 0, &[Push], "Push the strongest enemy here one node outward.", "a fierce gust bending the air between towers"),
    c("overclock", "Overclock", Protocol, Rare, 3, 0, 0, &[Allies(2)], "Your units here get +2.", "a processor glowing white-hot"),
    c("signal-jam", "Signal Jam", Protocol, Rare, 4, 0, 0, &[Enemies(-2)], "Enemies here get -2.", "broken radio waves shattering over a city"),
    c("tow-drone", "Tow Drone", Drone, Epic, 4, 4, 0, &[Push], "Push the strongest enemy here one node outward.", "a powerful drone pulling a cable taut"),
    c("foundry", "Foundry", Agent, Epic, 5, 3, 3, &[], "+3 after each round you hold this node.", "a master builder in a robotics foundry"),
    c("market-maker", "Market Maker", Agent, Epic, 5, 5, 0, &[Draw(1), Charge(2)], "Draw 1. +2 energy next turn.", "a trader surrounded by floating holographic charts"),
    c("storm-drone", "Storm Drone", Drone, Epic, 6, 7, 0, &[Enemies(-1)], "Enemies here get -1.", "a black storm drone crackling with light-blue lightning"),
    c("mesh-network", "Mesh Network", Protocol, Epic, 5, 0, 0, &[Allies(2), Adjacent(2)], "Your units here and next to here get +2.", "a web of light linking towers across a skyline"),
    c("blackout", "Blackout", Protocol, Epic, 6, 0, 0, &[Enemies(-4)], "Enemies here get -4.", "a city skyline going dark"),
    c("vyn-first-light", "Vyn, First Light", Agent, Legendary, 7, 8, 0, &[Allies(2), Draw(2)], "Your other units here get +2. Draw 2.", "a luminous AI companion made of white and light-blue light"),
    c("titan-airframe", "Titan Airframe", Drone, Legendary, 8, 14, 0, &[], "", "a colossal drone carrier above the clouds"),
    c("zero-hour", "Zero Hour", Protocol, Legendary, 8, 0, 0, &[Enemies(-7), Draw(1)], "Enemies here get -7. Draw 1.", "a frozen clock face shattering into light"),
];

pub fn card(id: &str) -> Option<&'static Card> {
    CARDS.iter().find(|c| c.id == id)
}

pub fn max_copies(c: &Card) -> u32 {
    if c.rarity == Legendary { 1 } else { MAX_COPIES }
}

/// What everyone starts with: two each of ten commons.
pub fn starter() -> Vec<String> {
    CARDS.iter().filter(|c| c.rarity == Common && !matches!(c.id, "power-cell" | "sentry")).flat_map(|c| [c.id.to_string(), c.id.to_string()]).collect()
}

/// `owned`: how many copies the player has (None: don't check, for bots).
pub fn check_deck(deck: &[String], owned: Option<&dyn Fn(&str) -> u32>) -> Result<(), String> {
    if deck.len() != DECK_SIZE {
        return Err(format!("A deck is exactly {DECK_SIZE} cards (this one has {}).", deck.len()));
    }
    for id in deck {
        let c = card(id).ok_or("There's a card in this deck that doesn't exist.")?;
        let n = deck.iter().filter(|x| *x == id).count() as u32;
        if n > max_copies(c) {
            return Err(format!("At most {} of {}.", max_copies(c), c.name));
        }
        if owned.is_some_and(|f| f(id) < n) {
            return Err(format!("You don't have {n} of {}.", c.name));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Action {
    Play { uid: u32, node: usize },
    Move { uid: u32, node: usize },
    EndTurn,
    Concede,
}

#[derive(Debug, Clone, Serialize)]
pub struct Unit {
    pub uid: u32,
    pub card: String,
    pub power: i32,
    /// can't move (again) this turn
    pub moved: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Side {
    pub signal: i32,
    pub energy: i32,
    charge: i32,
    deck: Vec<String>,
    pub hand: Vec<(u32, String)>,
    pub board: [Vec<Unit>; 5],
    pub played: u32,
}

#[derive(Debug, Clone)]
pub struct State {
    pub sides: [Side; 2],
    pub active: u8,
    pub round: u32,
    first: u8,
    second_half: bool,
    next_uid: u32,
    pub over: bool,
    pub winner: Option<u8>,
    pub reason: &'static str,
    pub log: Vec<(Option<u8>, String)>,
}

impl State {
    pub fn new(decks: [Vec<String>; 2], seed: u64) -> Result<State, String> {
        let mut rng = Rng::new(seed);
        let mut s = State { sides: Default::default(), active: 0, round: 1, first: 0, second_half: false, next_uid: 1, over: false, winner: None, reason: "", log: vec![] };
        for (p, mut deck) in decks.into_iter().enumerate() {
            check_deck(&deck, None)?;
            rng.shuffle(&mut deck);
            s.sides[p].deck = deck;
            for _ in 0..START_HAND {
                s.draw(p);
            }
        }
        s.first = rng.below(2) as u8;
        s.active = s.first;
        s.start_turn();
        Ok(s)
    }

    fn draw(&mut self, p: usize) {
        // a full hand leaves the card in the deck
        if self.sides[p].hand.len() < MAX_HAND
            && let Some(card) = self.sides[p].deck.pop()
        {
            self.sides[p].hand.push((self.next_uid, card));
            self.next_uid += 1;
        }
    }

    fn start_turn(&mut self) {
        let p = self.active as usize;
        let s = &mut self.sides[p];
        s.energy = self.round as i32 + s.charge;
        s.charge = 0;
        s.board.iter_mut().flatten().for_each(|u| u.moved = false);
        self.draw(p);
    }

    pub fn power(&self, p: usize, node: usize) -> i32 {
        self.sides[p].board[node].iter().map(|u| u.power).sum()
    }

    fn end_turn(&mut self) {
        if !self.second_half {
            self.second_half = true;
            self.active = 1 - self.active;
            return self.start_turn();
        }
        let mut gained = [0, 0];
        for (n, value) in NODES.iter().enumerate() {
            let (a, b) = (self.power(0, n), self.power(1, n));
            if a == b {
                continue;
            }
            let w = usize::from(b > a);
            gained[w] += value;
            for u in &mut self.sides[w].board[n] {
                u.power += card(&u.card).map_or(0, |c| c.growth);
            }
        }
        for p in 0..2 {
            self.sides[p].signal += gained[p];
            self.log.push((Some(p as u8), format!("scored {} signal in round {}.", gained[p], self.round)));
        }
        let (a, b) = (self.sides[0].signal, self.sides[1].signal);
        if (a.max(b) >= TARGET && a != b) || self.round == ROUNDS {
            let winner = if a == b { None } else { Some(u8::from(b > a)) };
            return self.finish(winner, if a.max(b) >= TARGET { "reached 25 signal" } else { "ahead after round 8" });
        }
        self.round += 1;
        self.second_half = false;
        // whoever went second goes first: they're already the active player
        self.start_turn();
    }

    fn finish(&mut self, winner: Option<u8>, reason: &'static str) {
        self.over = true;
        self.winner = winner;
        self.reason = if winner.is_none() { "level on signal" } else { reason };
    }

    pub fn forfeit(&mut self, p: u8) {
        if !self.over {
            self.finish(Some(1 - p), "forfeit");
        }
    }

    /// The active player ran out of time.
    pub fn timeout(&mut self) {
        if !self.over {
            self.end_turn();
        }
    }

    pub fn legal(&self, p: u8) -> Vec<Action> {
        if self.over || p != self.active {
            return vec![];
        }
        let s = &self.sides[p as usize];
        let mut out = vec![];
        for (uid, id) in &s.hand {
            let c = card(id).expect("card");
            if c.cost <= s.energy {
                out.extend((0..5).filter(|n| c.kind == Protocol || s.board[*n].len() < PER_NODE).map(|node| Action::Play { uid: *uid, node }));
            }
        }
        for (n, units) in s.board.iter().enumerate() {
            for u in units.iter().filter(|u| !u.moved && card(&u.card).is_some_and(|c| c.kind == Drone)) {
                for node in [n.wrapping_sub(1), n + 1] {
                    if node < 5 && s.board[node].len() < PER_NODE {
                        out.push(Action::Move { uid: u.uid, node });
                    }
                }
            }
        }
        out.push(Action::EndTurn);
        out
    }

    pub fn act(&mut self, p: u8, a: &Action) -> Result<(), String> {
        if self.over || p > 1 {
            return Err("The match is over.".into());
        }
        if *a == Action::Concede {
            self.finish(Some(1 - p), "conceded");
            return Ok(());
        }
        if p != self.active {
            return Err("It's not your turn.".into());
        }
        if !self.legal(p).contains(a) {
            return Err("You can't do that: check its cost, and that the node has room.".into());
        }
        let me = p as usize;
        match *a {
            Action::Play { uid, node } => {
                let i = self.sides[me].hand.iter().position(|h| h.0 == uid).ok_or("That card isn't in your hand.")?;
                let (_, id) = self.sides[me].hand.remove(i);
                let c = card(&id).ok_or("Unknown card.")?;
                self.sides[me].energy -= c.cost;
                self.sides[me].played += 1;
                self.log.push((Some(p), format!("played {} on node {}.", c.name, node + 1)));
                if c.kind != Protocol {
                    self.sides[me].board[node].push(Unit { uid, card: id, power: c.power, moved: true });
                }
                for fx in c.fx {
                    self.apply(me, node, uid, *fx);
                }
                for s in &mut self.sides {
                    s.board.iter_mut().for_each(|b| b.retain(|u| u.power > 0));
                }
            }
            Action::Move { uid, node } => {
                for n in 0..5 {
                    if let Some(i) = self.sides[me].board[n].iter().position(|u| u.uid == uid) {
                        let mut u = self.sides[me].board[n].remove(i);
                        u.moved = true;
                        self.sides[me].board[node].push(u);
                        break;
                    }
                }
            }
            Action::EndTurn => self.end_turn(),
            Action::Concede => {}
        }
        Ok(())
    }

    fn strongest(&self, p: usize, node: usize) -> Option<usize> {
        // ties go to the one placed first
        let units = &self.sides[p].board[node];
        (0..units.len()).max_by_key(|i| (units[*i].power, std::cmp::Reverse(*i)))
    }

    fn apply(&mut self, me: usize, node: usize, uid: u32, fx: Fx) {
        let foe = 1 - me;
        let add = |units: &mut Vec<Unit>, n: i32, skip: u32| units.iter_mut().filter(|u| u.uid != skip).for_each(|u| u.power += n);
        match fx {
            Allies(n) => add(&mut self.sides[me].board[node], n, uid),
            Adjacent(n) => {
                for x in [node.wrapping_sub(1), node + 1] {
                    if x < 5 {
                        add(&mut self.sides[me].board[x], n, uid);
                    }
                }
            }
            Enemies(n) => add(&mut self.sides[foe].board[node], n, 0),
            Strongest(n) => {
                if let Some(i) = self.strongest(foe, node) {
                    self.sides[foe].board[node][i].power += n;
                }
            }
            Behind(n) | Alone(n) => {
                let ok = if matches!(fx, Behind(_)) { self.power(foe, node) > self.power(me, node) } else { self.sides[me].board[node].len() == 1 };
                if ok && let Some(u) = self.sides[me].board[node].iter_mut().find(|u| u.uid == uid) {
                    u.power += n;
                }
            }
            Draw(n) => (0..n).for_each(|_| self.draw(me)),
            Charge(n) => self.sides[me].charge += n,
            Push => {
                let to = if node <= 2 { node.wrapping_sub(1) } else { node + 1 };
                if to < 5
                    && self.sides[foe].board[to].len() < PER_NODE
                    && let Some(i) = self.strongest(foe, node)
                {
                    let u = self.sides[foe].board[node].remove(i);
                    self.sides[foe].board[to].push(u);
                }
            }
        }
    }

    /// The match as `me` sees it: never the other hand, or either deck's order.
    pub fn view(&self, me: Option<u8>) -> Value {
        let side = |p: usize| {
            let s = &self.sides[p];
            json!({
                "signal": s.signal, "energy": s.energy, "deck": s.deck.len(), "handCount": s.hand.len(), "board": s.board,
                "hand": (me == Some(p as u8)).then(|| s.hand.iter().map(|(uid, card)| json!({ "uid": uid, "card": card })).collect::<Vec<_>>()),
            })
        };
        json!({
            "you": me, "active": self.active, "round": self.round, "lastTurn": self.second_half, "over": self.over, "winner": self.winner, "reason": self.reason,
            "sides": [side(0), side(1)], "legal": me.map_or(vec![], |p| self.legal(p)),
            "log": self.log.iter().rev().take(12).map(|(p, t)| json!({ "player": p, "text": t })).collect::<Vec<_>>(),
        })
    }
}

// ---------- Bots ----------

fn score(s: &State, p: usize) -> f64 {
    let foe = 1 - p;
    if s.over {
        return s.winner.map_or(0.0, |w| if w as usize == p { 1e6 } else { -1e6 });
    }
    let mut v = (s.sides[p].signal - s.sides[foe].signal) as f64 * 2.0 + s.sides[p].hand.len() as f64 * 0.5 + s.sides[p].charge as f64 * 0.5;
    for (n, value) in NODES.iter().enumerate() {
        let d = (s.power(p, n) - s.power(foe, n)) as f64;
        // winning a node matters most, and a lead is worth more until it's safe
        let hold = if d > 0.0 { 1.0 } else if d < 0.0 { -1.0 } else { 0.0 };
        v += *value as f64 * (hold + (d / 6.0).clamp(-1.0, 1.0)) + d * 0.15;
        let growth: i32 = s.sides[p].board[n].iter().map(|u| card(&u.card).map_or(0, |c| c.growth)).sum();
        if d > 0.0 {
            v += growth as f64 * 0.6;
        }
    }
    v
}

/// The bot's next action. Easy bots often play at random; hard bots look one action further.
pub fn bot(s: &State, p: u8, level: &str, rng: &mut Rng) -> Action {
    let options: Vec<Action> = s.legal(p).into_iter().filter(|a| *a != Action::EndTurn).collect();
    if options.is_empty() {
        return Action::EndTurn;
    }
    if level == "easy" && rng.unit() < 0.6 {
        return options[rng.below(options.len())].clone();
    }
    let value = |s: &State, a: &Action| {
        let mut n = s.clone();
        n.act(p, a).ok().map(|_| (score(&n, p as usize), n))
    };
    let mut best = (score(s, p as usize) + 1e-6, Action::EndTurn);
    for a in options {
        let Some((mut v, n)) = value(s, &a) else { continue };
        if level == "hard" {
            for b in n.legal(p).iter().filter(|b| **b != Action::EndTurn) {
                v = v.max(value(&n, b).map_or(v, |x| x.0));
            }
        }
        if v > best.0 {
            best = (v, a);
        }
    }
    best.1
}

/// A deck for a bot: the starter, with rarer cards swapped in as it gets harder.
pub fn bot_deck(level: &str) -> Vec<String> {
    let mut deck = starter();
    let swaps: &[&str] = match level {
        "easy" => &[],
        "hard" => &["negotiator", "heavy-hauler", "swarm-lead", "solar-farm", "storm-drone", "foundry", "titan-airframe", "vyn-first-light"],
        _ => &["negotiator", "heavy-hauler", "swarm-lead", "overclock"],
    };
    for (i, id) in swaps.iter().enumerate() {
        // one copy each of different commons makes way
        deck[i * 2] = id.to_string();
    }
    deck
}

// ---------- Capsules ----------

/// Chances per thousand for a card: common, rare, epic, legendary. Published with the catalog.
pub const ODDS: [(Rarity, u32); 4] = [(Common, 700), (Rare, 220), (Epic, 65), (Legendary, 15)];
pub const CAPSULE_CARDS: usize = 5;
/// In CORE.
pub const CAPSULE_COST: u32 = 33;
/// CORE everyone starts with.
pub const STARTING_CORE: u32 = 99;
/// At least one epic or better in every this many capsules.
pub const PITY: i32 = 10;

/// How many more cards someone could still use.
pub fn missing(have: &dyn Fn(&str) -> u32) -> usize {
    CARDS.iter().map(|c| max_copies(c).saturating_sub(have(c.id)) as usize).sum()
}

/// A capsule's price: less, card for card, when fewer than five are left to find.
pub fn capsule_cost(missing: usize) -> u32 {
    (CAPSULE_COST * missing.min(CAPSULE_CARDS) as u32).div_ceil(CAPSULE_CARDS as u32)
}

/// What a capsule holds: only cards the player can still use, so it's never wasted. The last is
/// rare or better, and the capsule that completes the guarantee has an epic or better. When every
/// card of a rarity is collected, the next rarer one takes its place (or, past legendary, the most
/// valuable one left). `roll(n)` gives a fair 0..n.
pub fn capsule(since: i32, have: &dyn Fn(&str) -> u32, mut roll: impl FnMut(usize) -> usize) -> Vec<&'static Card> {
    let mut out: Vec<&'static Card> = vec![];
    for i in 1..=CAPSULE_CARDS.min(missing(have)) {
        let last = i == CAPSULE_CARDS;
        let lucky = out.iter().any(|c| matches!(c.rarity, Epic | Legendary));
        let from = if last && since + 1 >= PITY && !lucky { &ODDS[2..] } else if last { &ODDS[1..] } else { &ODDS[..] };
        let mut x = roll(from.iter().map(|o| o.1 as usize).sum()) as u32;
        let picked = from.iter().position(|o| if x < o.1 { true } else { x -= o.1; false }).unwrap_or(0) + ODDS.len() - from.len();
        let left = |r: usize| -> Vec<&'static Card> {
            CARDS.iter().filter(|c| c.rarity == ODDS[r].0 && have(c.id) + (out.iter().filter(|o| o.id == c.id).count() as u32) < max_copies(c)).collect()
        };
        let Some(pool) = (picked..ODDS.len()).chain((0..picked).rev()).map(left).find(|p| !p.is_empty()) else { break };
        let card = pool[roll(pool.len())];
        out.push(card);
    }
    out
}

pub fn catalog() -> Value {
    json!({
        "cards": CARDS.iter().map(|c| json!({ "id": c.id, "name": c.name, "kind": c.kind, "rarity": c.rarity, "cost": c.cost, "power": c.power, "text": c.text, "art": c.art, "max": max_copies(c) })).collect::<Vec<_>>(),
        "nodes": NODES, "perNode": PER_NODE, "target": TARGET, "rounds": ROUNDS, "deckSize": DECK_SIZE,
        "capsule": { "cost": CAPSULE_COST, "cards": CAPSULE_CARDS, "pity": PITY, "starting": STARTING_CORE, "odds": ODDS.iter().map(|(r, n)| json!({ "rarity": r, "perThousand": n })).collect::<Vec<_>>() },
    })
}
