//! Kizuna: a two-player card game, played on the server.
//!
//! - Each player has a leader (25 health) and a 30-card deck from the leader's house plus neutral
//!   cards. Bond is the resource: one more each turn, up to 10, refilled every turn.
//! - Units fight on a board of five. They can't attack on the turn they're played unless they're
//!   Swift; enemy Guards must be attacked first. Arts are one-shot effects.
//! - The bond: Linked abilities work while you control another unit of the same house.
//! - Kizuna Burst: the leader's gauge fills as your leader takes damage (1 a point) and as your units
//!   fall (2 each). At 8 the leader unleashes their Burst, once a game.
//! - The first player skips their first draw; the second starts with one more card and a Kizuna
//!   Spark.
//!
//! The server is the only place a game is played: players send [`Action`]s, the state answers with
//! [`Event`]s, and each player sees their own [`State::view`]. Shuffles and random targets come
//! from the game's seed, so a game can be replayed from its seed and its actions.

pub mod bot;
pub mod cards;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::rng::Rng;
use cards::{card, kw, leader, CardDef, Cond, Effect, Kind, Pick, Tg, When};

pub const LEADER_HP: i32 = 25;
pub const MAX_BOND: i32 = 10;
pub const BOARD: usize = 5;
pub const MAX_HAND: usize = 9;
pub const BURST_COST: i32 = 8;
pub const START_HAND: usize = 4;
/// A game that goes this long is a draw.
pub const MAX_TURNS: u32 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Target {
    Leader { player: u8 },
    Unit { uid: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Action {
    Play { uid: u32, target: Option<Target> },
    Attack { uid: u32, target: Target },
    Burst { target: Option<Target> },
    EndTurn,
    Concede,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InHand {
    pub uid: u32,
    pub card: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Unit {
    pub uid: u32,
    pub card: String,
    pub atk: i32,
    pub hp: i32,
    pub max_hp: i32,
    pub keywords: u16,
    pub attacks_left: u8,
    /// turns of its owner it still sits out
    pub frozen: u8,
}

impl Unit {
    pub fn has(&self, k: u16) -> bool {
        self.keywords & k != 0
    }
    fn def(&self) -> &'static CardDef {
        card(&self.card).expect("unit card")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Side {
    pub leader: String,
    pub hp: i32,
    pub bond: i32,
    pub max_bond: i32,
    pub burst: i32,
    pub burst_used: bool,
    pub deck: Vec<String>,
    pub hand: Vec<InHand>,
    pub board: Vec<Unit>,
    pub fatigue: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "e", rename_all = "camelCase")]
pub enum Event {
    Turn { player: u8, turn: u32 },
    Draw { player: u8, uid: Option<u32>, card: Option<String>, burned: bool },
    Fatigue { player: u8, n: i32 },
    Play { player: u8, uid: u32, card: String, target: Option<Target> },
    Summon { player: u8, uid: u32, card: String },
    Attack { player: u8, uid: u32, target: Target },
    Damage { target: Target, n: i32, blocked: bool },
    Heal { target: Target, n: i32 },
    Buff { uid: u32, atk: i32, hp: i32 },
    Freeze { uid: u32 },
    Bounce { uid: u32, player: u8 },
    Death { uid: u32, player: u8, card: String },
    Keyword { uid: u32, keywords: u16 },
    Bond { player: u8, n: i32 },
    Burst { player: u8, leader: String },
    End { winner: Option<u8>, reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub sides: [Side; 2],
    pub active: u8,
    pub turn: u32,
    pub next_uid: u32,
    pub rng: Rng,
    pub over: bool,
    pub winner: Option<u8>,
    pub reason: String,
    /// everything that happened, in order (players see their own view of it)
    pub log: Vec<Event>,
}

fn other(p: u8) -> u8 {
    1 - p
}

impl State {
    /// A new game: decks shuffled from `seed`, player 0 goes first. Player 1 starts with one more
    /// card and a Kizuna Spark.
    pub fn new(leaders: [&str; 2], decks: [Vec<String>; 2], seed: u64) -> Result<State, String> {
        let mut rng = Rng::new(seed);
        let mut sides = Vec::with_capacity(2);
        for p in 0..2 {
            cards::check_deck(leaders[p], &decks[p])?;
            let mut deck = decks[p].clone();
            rng.shuffle(&mut deck);
            sides.push(Side { leader: leaders[p].to_string(), hp: LEADER_HP, bond: 0, max_bond: 0, burst: 0, burst_used: false, deck, hand: vec![], board: vec![], fatigue: 0 });
        }
        let sides: [Side; 2] = [sides.remove(0), sides.remove(0)];
        let mut s = State { sides, active: 0, turn: 0, next_uid: 1, rng, over: false, winner: None, reason: String::new(), log: vec![] };
        for _ in 0..START_HAND {
            s.draw(0);
            s.draw(1);
        }
        s.draw(1);
        let uid = s.uid();
        s.sides[1].hand.push(InHand { uid, card: "kizuna-spark".into() });
        s.start_turn();
        Ok(s)
    }

    fn uid(&mut self) -> u32 {
        let u = self.next_uid;
        self.next_uid += 1;
        u
    }

    fn emit(&mut self, e: Event) {
        self.log.push(e);
    }

    // ---------- turns ----------

    fn start_turn(&mut self) {
        self.turn += 1;
        let p = self.active;
        let side = &mut self.sides[p as usize];
        side.max_bond = (side.max_bond + 1).min(MAX_BOND);
        side.bond = side.max_bond;
        for u in side.board.iter_mut() {
            if u.frozen > 0 {
                u.frozen -= 1;
                u.attacks_left = 0;
            } else {
                u.attacks_left = if u.has(kw::TWIN) { 2 } else { 1 };
            }
        }
        self.emit(Event::Turn { player: p, turn: self.turn });
        if self.turn > MAX_TURNS {
            self.finish(None, "The game ran out of turns.");
            return;
        }
        // the first player skips their first draw
        if self.turn > 1 {
            self.draw(p);
        }
        self.trigger_all(p, When::TurnStart);
        self.cleanup();
    }

    fn end_turn(&mut self) {
        let p = self.active;
        self.trigger_all(p, When::TurnEnd);
        self.cleanup();
        if self.over {
            return;
        }
        self.active = other(p);
        self.start_turn();
    }

    fn draw(&mut self, p: u8) {
        let side = &mut self.sides[p as usize];
        match side.deck.pop() {
            Some(c) => {
                if side.hand.len() >= MAX_HAND {
                    self.emit(Event::Draw { player: p, uid: None, card: Some(c), burned: true });
                } else {
                    let uid = self.next_uid;
                    self.next_uid += 1;
                    let side = &mut self.sides[p as usize];
                    side.hand.push(InHand { uid, card: c.clone() });
                    self.emit(Event::Draw { player: p, uid: Some(uid), card: Some(c), burned: false });
                }
            }
            None => {
                side.fatigue += 1;
                let n = side.fatigue;
                self.emit(Event::Fatigue { player: p, n });
                self.hurt_leader(p, n);
            }
        }
    }

    fn finish(&mut self, winner: Option<u8>, reason: &str) {
        if self.over {
            return;
        }
        self.over = true;
        self.winner = winner;
        self.reason = reason.to_string();
        self.emit(Event::End { winner, reason: reason.to_string() });
    }

    // ---------- lookups ----------

    pub fn find_unit(&self, uid: u32) -> Option<(u8, usize)> {
        for p in 0..2u8 {
            if let Some(i) = self.sides[p as usize].board.iter().position(|u| u.uid == uid) {
                return Some((p, i));
            }
        }
        None
    }

    fn unit_mut(&mut self, uid: u32) -> Option<&mut Unit> {
        let (p, i) = self.find_unit(uid)?;
        Some(&mut self.sides[p as usize].board[i])
    }

    fn linked(&self, p: u8, uid: u32, house: &str) -> bool {
        house != "neutral" && self.sides[p as usize].board.iter().any(|u| u.uid != uid && u.def().house == house)
    }

    /// Whether `t` is a valid choice for a card or Burst whose owner is `p`.
    pub fn valid_pick(&self, p: u8, pick: Pick, t: Target) -> bool {
        match t {
            Target::Leader { player } => {
                if player > 1 {
                    return false;
                }
                match pick {
                    Pick::Any => true,
                    Pick::EnemyAny => player == other(p),
                    _ => false,
                }
            }
            Target::Unit { uid } => {
                let Some((owner, i)) = self.find_unit(uid) else { return false };
                let u = &self.sides[owner as usize].board[i];
                // enemy Stealth units can't be chosen
                if owner != p && u.has(kw::STEALTH) {
                    return false;
                }
                match pick {
                    Pick::AnyUnit | Pick::Any => true,
                    Pick::EnemyUnit | Pick::EnemyAny => owner != p,
                    Pick::AllyUnit => owner == p,
                }
            }
        }
    }

    fn pick_options(&self, p: u8, pick: Pick) -> Vec<Target> {
        let mut out = vec![];
        for pl in 0..2u8 {
            let t = Target::Leader { player: pl };
            if self.valid_pick(p, pick, t) {
                out.push(t);
            }
            for u in &self.sides[pl as usize].board {
                let t = Target::Unit { uid: u.uid };
                if self.valid_pick(p, pick, t) {
                    out.push(t);
                }
            }
        }
        out
    }

    /// What a unit may attack: Guards first; Stealth units can't be attacked.
    pub fn attack_targets(&self, p: u8) -> Vec<Target> {
        let enemy = &self.sides[other(p) as usize];
        let visible: Vec<&Unit> = enemy.board.iter().filter(|u| !u.has(kw::STEALTH)).collect();
        let guards: Vec<Target> = visible.iter().filter(|u| u.has(kw::GUARD)).map(|u| Target::Unit { uid: u.uid }).collect();
        if !guards.is_empty() {
            return guards;
        }
        let mut t: Vec<Target> = visible.iter().map(|u| Target::Unit { uid: u.uid }).collect();
        t.push(Target::Leader { player: other(p) });
        t
    }

    // ---------- actions ----------

    /// Every action `p` can take now (for bots and hints).
    pub fn legal(&self, p: u8) -> Vec<Action> {
        if self.over || p != self.active {
            return vec![];
        }
        let mut out = vec![];
        let side = &self.sides[p as usize];
        for h in &side.hand {
            let c = card(&h.card).expect("card");
            if c.cost > side.bond || (c.kind == Kind::Unit && side.board.len() >= BOARD) {
                continue;
            }
            match c.pick {
                Some(pick) => {
                    let opts = self.pick_options(p, pick);
                    if opts.is_empty() {
                        if c.kind == Kind::Unit {
                            out.push(Action::Play { uid: h.uid, target: None });
                        }
                    } else {
                        out.extend(opts.into_iter().map(|t| Action::Play { uid: h.uid, target: Some(t) }));
                    }
                }
                None => out.push(Action::Play { uid: h.uid, target: None }),
            }
        }
        let targets = self.attack_targets(p);
        for u in &side.board {
            if u.attacks_left > 0 && u.atk > 0 {
                out.extend(targets.iter().map(|t| Action::Attack { uid: u.uid, target: *t }));
            }
        }
        if !side.burst_used && side.burst >= BURST_COST {
            let l = leader(&side.leader).expect("leader");
            match l.pick {
                Some(pick) => out.extend(self.pick_options(p, pick).into_iter().map(|t| Action::Burst { target: Some(t) })),
                None => out.push(Action::Burst { target: None }),
            }
        }
        out.push(Action::EndTurn);
        out
    }

    /// Apply `p`'s action, or say why it can't be done. Returns the events it caused.
    pub fn act(&mut self, p: u8, action: &Action) -> Result<Vec<Event>, String> {
        if self.over {
            return Err("The game is over.".into());
        }
        let from = self.log.len();
        if let Action::Concede = action {
            self.finish(Some(other(p)), "conceded");
            return Ok(self.log[from..].to_vec());
        }
        if p != self.active {
            return Err("It's not your turn.".into());
        }
        match action {
            Action::Play { uid, target } => self.play(p, *uid, *target)?,
            Action::Attack { uid, target } => self.attack(p, *uid, *target)?,
            Action::Burst { target } => self.burst(p, *target)?,
            Action::EndTurn => self.end_turn(),
            Action::Concede => unreachable!(),
        }
        Ok(self.log[from..].to_vec())
    }

    /// The active player's turn ends (their time ran out).
    pub fn timeout(&mut self) -> Vec<Event> {
        let from = self.log.len();
        if !self.over {
            self.end_turn();
        }
        self.log[from..].to_vec()
    }

    fn play(&mut self, p: u8, uid: u32, target: Option<Target>) -> Result<(), String> {
        let side = &self.sides[p as usize];
        let hi = side.hand.iter().position(|h| h.uid == uid).ok_or("That card isn't in your hand.")?;
        let c = card(&side.hand[hi].card).ok_or("Unknown card.")?;
        if c.cost > side.bond {
            return Err(format!("{} costs {} Bond; you have {}.", c.name, c.cost, side.bond));
        }
        if c.kind == Kind::Unit && side.board.len() >= BOARD {
            return Err("Your board is full.".into());
        }
        let target = match c.pick {
            Some(pick) => {
                let opts = self.pick_options(p, pick);
                match target {
                    Some(t) if self.valid_pick(p, pick, t) => Some(t),
                    Some(_) => return Err("That isn't a valid target.".into()),
                    None if opts.is_empty() && c.kind == Kind::Unit => None,
                    None => return Err(format!("{} needs a target.", c.name)),
                }
            }
            None => None,
        };
        let side = &mut self.sides[p as usize];
        side.bond -= c.cost;
        side.hand.remove(hi);
        self.emit(Event::Play { player: p, uid, card: c.id.into(), target });
        let this = if c.kind == Kind::Unit {
            let swift = c.keywords & kw::SWIFT != 0;
            let attacks = if swift { if c.keywords & kw::TWIN != 0 { 2 } else { 1 } } else { 0 };
            self.sides[p as usize].board.push(Unit { uid, card: c.id.into(), atk: c.atk, hp: c.hp, max_hp: c.hp, keywords: c.keywords, attacks_left: attacks, frozen: 0 });
            Some(uid)
        } else {
            None
        };
        for a in c.abilities.iter().filter(|a| a.when == When::Play) {
            if a.cond == Cond::Linked && !self.linked(p, uid, c.house) {
                continue;
            }
            self.apply(p, this, target, &a.effect);
        }
        self.cleanup();
        Ok(())
    }

    fn attack(&mut self, p: u8, uid: u32, target: Target) -> Result<(), String> {
        let (owner, i) = self.find_unit(uid).ok_or("That unit isn't on the board.")?;
        if owner != p {
            return Err("That isn't your unit.".into());
        }
        let u = &self.sides[p as usize].board[i];
        if u.attacks_left == 0 {
            return Err(if u.frozen > 0 { "That unit is frozen." } else { "That unit can't attack right now." }.into());
        }
        if u.atk <= 0 {
            return Err("That unit has no attack.".into());
        }
        if !self.attack_targets(p).contains(&target) {
            return Err("You can't attack that (a Guard is in the way, or it's hidden).".into());
        }
        let def = u.def();
        let (atk, pierce, drain) = (u.atk, u.has(kw::PIERCE), u.has(kw::DRAIN));
        {
            let u = &mut self.sides[p as usize].board[i];
            u.attacks_left -= 1;
            // attacking reveals a Stealth unit
            u.keywords &= !kw::STEALTH;
        }
        self.emit(Event::Attack { player: p, uid, target });
        for a in def.abilities.iter().filter(|a| a.when == When::Attack) {
            if a.cond == Cond::Linked && !self.linked(p, uid, def.house) {
                continue;
            }
            self.apply(p, Some(uid), Some(target), &a.effect);
        }
        match target {
            Target::Leader { player } => {
                let dealt = self.hurt_leader(player, atk);
                if drain {
                    self.heal_leader(p, dealt);
                }
            }
            Target::Unit { uid: tu } => {
                let Some((_, ti)) = self.find_unit(tu) else { return Ok(()) };
                let defender = &self.sides[other(p) as usize].board[ti];
                let (d_atk, d_hp, d_drain) = (defender.atk, defender.hp, defender.has(kw::DRAIN));
                let dealt = self.hurt_unit(tu, atk);
                if pierce && dealt > 0 && atk > d_hp {
                    self.hurt_leader(other(p), atk - d_hp);
                }
                if drain {
                    self.heal_leader(p, dealt);
                }
                if d_atk > 0 {
                    let back = self.hurt_unit(uid, d_atk);
                    if d_drain {
                        self.heal_leader(other(p), back);
                    }
                }
            }
        }
        self.cleanup();
        Ok(())
    }

    fn burst(&mut self, p: u8, target: Option<Target>) -> Result<(), String> {
        let side = &self.sides[p as usize];
        if side.burst_used {
            return Err("Your Burst is spent.".into());
        }
        if side.burst < BURST_COST {
            return Err(format!("The Burst gauge is at {}/{BURST_COST}.", side.burst));
        }
        let l = leader(&side.leader).ok_or("Unknown leader.")?;
        let target = match l.pick {
            Some(pick) => match target {
                Some(t) if self.valid_pick(p, pick, t) => Some(t),
                _ => return Err("Choose a target for your Burst.".into()),
            },
            None => None,
        };
        let side = &mut self.sides[p as usize];
        side.burst_used = true;
        side.burst = 0;
        self.emit(Event::Burst { player: p, leader: l.id.into() });
        for e in l.burst {
            self.apply(p, None, target, e);
        }
        self.cleanup();
        Ok(())
    }

    // ---------- effects ----------

    fn resolve(&mut self, p: u8, this: Option<u32>, chosen: Option<Target>, to: Tg) -> Vec<Target> {
        let units = |s: &State, pl: u8| -> Vec<Target> { s.sides[pl as usize].board.iter().map(|u| Target::Unit { uid: u.uid }).collect() };
        match to {
            Tg::Chosen => chosen.into_iter().collect(),
            Tg::This => this.map(|uid| Target::Unit { uid }).into_iter().collect(),
            Tg::EnemyLeader => vec![Target::Leader { player: other(p) }],
            Tg::OwnLeader => vec![Target::Leader { player: p }],
            Tg::AllEnemyUnits => units(self, other(p)),
            Tg::AllAllyUnits => units(self, p),
            Tg::OtherAllyUnits => units(self, p).into_iter().filter(|t| Some(*t) != this.map(|uid| Target::Unit { uid })).collect(),
            Tg::AllUnits => {
                let mut v = units(self, p);
                v.extend(units(self, other(p)));
                v
            }
            Tg::RandomEnemyUnit => {
                let v = units(self, other(p));
                if v.is_empty() {
                    vec![]
                } else {
                    let i = self.rng.below(v.len());
                    vec![v[i]]
                }
            }
        }
    }

    fn apply(&mut self, p: u8, this: Option<u32>, chosen: Option<Target>, e: &Effect) {
        match *e {
            Effect::Damage { to, n } => {
                for t in self.resolve(p, this, chosen, to) {
                    match t {
                        Target::Leader { player } => {
                            self.hurt_leader(player, n);
                        }
                        Target::Unit { uid } => {
                            self.hurt_unit(uid, n);
                        }
                    }
                }
            }
            Effect::Heal { to, n } => {
                for t in self.resolve(p, this, chosen, to) {
                    match t {
                        Target::Leader { player } => {
                            self.heal_leader(player, n);
                        }
                        Target::Unit { uid } => {
                            if let Some(u) = self.unit_mut(uid) {
                                let before = u.hp;
                                u.hp = (u.hp + n).min(u.max_hp);
                                let healed = u.hp - before;
                                self.emit(Event::Heal { target: t, n: healed });
                            }
                        }
                    }
                }
            }
            Effect::Draw { n } => {
                for _ in 0..n {
                    self.draw(p);
                }
            }
            Effect::Buff { to, atk, hp } => {
                for t in self.resolve(p, this, chosen, to) {
                    if let Target::Unit { uid } = t {
                        if let Some(u) = self.unit_mut(uid) {
                            u.atk = (u.atk + atk).max(0);
                            u.hp += hp;
                            u.max_hp += hp;
                            self.emit(Event::Buff { uid, atk, hp });
                        }
                    }
                }
            }
            Effect::Destroy { to } => {
                for t in self.resolve(p, this, chosen, to) {
                    if let Target::Unit { uid } = t {
                        if let Some(u) = self.unit_mut(uid) {
                            u.hp = 0;
                        }
                    }
                }
            }
            Effect::Freeze { to } => {
                for t in self.resolve(p, this, chosen, to) {
                    if let Target::Unit { uid } = t {
                        if let Some(u) = self.unit_mut(uid) {
                            u.frozen = 1;
                            u.attacks_left = 0;
                            self.emit(Event::Freeze { uid });
                        }
                    }
                }
            }
            Effect::Summon { card: id, n } => {
                let Some(c) = card(id) else { return };
                for _ in 0..n {
                    if self.sides[p as usize].board.len() >= BOARD {
                        break;
                    }
                    let uid = self.uid();
                    self.sides[p as usize].board.push(Unit { uid, card: c.id.into(), atk: c.atk, hp: c.hp, max_hp: c.hp, keywords: c.keywords, attacks_left: 0, frozen: 0 });
                    self.emit(Event::Summon { player: p, uid, card: c.id.into() });
                }
            }
            Effect::Bounce { to } => {
                for t in self.resolve(p, this, chosen, to) {
                    if let Target::Unit { uid } = t {
                        self.bounce(uid);
                    }
                }
            }
            Effect::BounceCheap { cost } => {
                let uids: Vec<u32> = self.sides[other(p) as usize].board.iter().filter(|u| u.def().cost <= cost).map(|u| u.uid).collect();
                for uid in uids {
                    self.bounce(uid);
                }
            }
            Effect::GainBond { n } => {
                self.sides[p as usize].bond += n;
                self.emit(Event::Bond { player: p, n });
            }
            Effect::Give { to, keywords } => {
                for t in self.resolve(p, this, chosen, to) {
                    if let Target::Unit { uid } = t {
                        if let Some(u) = self.unit_mut(uid) {
                            u.keywords |= keywords;
                            self.emit(Event::Keyword { uid, keywords });
                        }
                    }
                }
            }
            Effect::Ready { to } => {
                for t in self.resolve(p, this, chosen, to) {
                    if let Target::Unit { uid } = t {
                        if let Some(u) = self.unit_mut(uid) {
                            if u.frozen == 0 {
                                u.attacks_left = u.attacks_left.max(1);
                            }
                        }
                    }
                }
            }
        }
    }

    fn bounce(&mut self, uid: u32) {
        let Some((owner, i)) = self.find_unit(uid) else { return };
        let u = self.sides[owner as usize].board.remove(i);
        let def = u.def();
        self.emit(Event::Bounce { uid, player: owner });
        // tokens vanish; a full hand loses the card
        if !def.token && self.sides[owner as usize].hand.len() < MAX_HAND {
            let nu = self.uid();
            self.sides[owner as usize].hand.push(InHand { uid: nu, card: u.card });
        }
    }

    /// Damage a unit; returns what it actually took (a Shield takes the hit instead).
    fn hurt_unit(&mut self, uid: u32, n: i32) -> i32 {
        if n <= 0 {
            return 0;
        }
        let Some(u) = self.unit_mut(uid) else { return 0 };
        if u.has(kw::SHIELD) {
            u.keywords &= !kw::SHIELD;
            self.emit(Event::Damage { target: Target::Unit { uid }, n: 0, blocked: true });
            return 0;
        }
        let dealt = n.min(u.hp.max(0));
        u.hp -= n;
        self.emit(Event::Damage { target: Target::Unit { uid }, n, blocked: false });
        dealt
    }

    fn hurt_leader(&mut self, player: u8, n: i32) -> i32 {
        if n <= 0 {
            return 0;
        }
        let side = &mut self.sides[player as usize];
        let dealt = n.min(side.hp.max(0));
        side.hp -= n;
        if !side.burst_used {
            side.burst = (side.burst + dealt).min(BURST_COST);
        }
        self.emit(Event::Damage { target: Target::Leader { player }, n, blocked: false });
        dealt
    }

    fn heal_leader(&mut self, player: u8, n: i32) -> i32 {
        if n <= 0 {
            return 0;
        }
        let side = &mut self.sides[player as usize];
        let before = side.hp;
        side.hp = (side.hp + n).min(LEADER_HP);
        let healed = side.hp - before;
        self.emit(Event::Heal { target: Target::Leader { player }, n: healed });
        healed
    }

    fn trigger_all(&mut self, p: u8, when: When) {
        let uids: Vec<u32> = self.sides[p as usize].board.iter().map(|u| u.uid).collect();
        for uid in uids {
            let Some((_, i)) = self.find_unit(uid) else { continue };
            let def = self.sides[p as usize].board[i].def();
            for a in def.abilities.iter().filter(|a| a.when == when) {
                if a.cond == Cond::Linked && !self.linked(p, uid, def.house) {
                    continue;
                }
                self.apply(p, Some(uid), None, &a.effect);
            }
        }
    }

    /// Remove the fallen (running their Death abilities), then check for a winner.
    fn cleanup(&mut self) {
        for _ in 0..8 {
            let mut dead: Vec<(u8, Unit)> = vec![];
            for p in 0..2u8 {
                let side = &mut self.sides[p as usize];
                let mut i = 0;
                while i < side.board.len() {
                    if side.board[i].hp <= 0 {
                        dead.push((p, side.board.remove(i)));
                    } else {
                        i += 1;
                    }
                }
            }
            if dead.is_empty() {
                break;
            }
            for (p, u) in dead {
                self.emit(Event::Death { uid: u.uid, player: p, card: u.card.clone() });
                let side = &mut self.sides[p as usize];
                if !side.burst_used {
                    side.burst = (side.burst + 2).min(BURST_COST);
                }
                let def = u.def();
                for a in def.abilities.iter().filter(|a| a.when == When::Death) {
                    self.apply(p, None, None, &a.effect);
                }
            }
        }
        let (a, b) = (self.sides[0].hp <= 0, self.sides[1].hp <= 0);
        match (a, b) {
            (true, true) => self.finish(None, "Both leaders fell."),
            (true, false) => self.finish(Some(1), "leader defeated"),
            (false, true) => self.finish(Some(0), "leader defeated"),
            _ => {}
        }
    }

    // ---------- views ----------

    fn unit_view(u: &Unit) -> Value {
        json!({ "uid": u.uid, "card": u.card, "atk": u.atk, "hp": u.hp, "maxHp": u.max_hp, "keywords": keywords(u.keywords), "attacksLeft": u.attacks_left, "frozen": u.frozen > 0 })
    }

    /// What player `me` sees: their own hand, the other hand's size, both boards.
    pub fn view(&self, me: u8) -> Value {
        let side_view = |p: u8| {
            let s = &self.sides[p as usize];
            let mine = p == me;
            json!({
                "leader": s.leader, "hp": s.hp, "bond": s.bond, "maxBond": s.max_bond, "burst": s.burst, "burstUsed": s.burst_used,
                "deck": s.deck.len(), "handCount": s.hand.len(), "fatigue": s.fatigue,
                "hand": if mine { json!(s.hand.iter().map(|h| json!({ "uid": h.uid, "card": h.card })).collect::<Vec<_>>()) } else { Value::Null },
                "board": s.board.iter().map(Self::unit_view).collect::<Vec<_>>(),
            })
        };
        let legal = if me == self.active && !self.over { self.legal(me) } else { vec![] };
        json!({
            "you": me, "active": self.active, "turn": self.turn, "over": self.over, "winner": self.winner, "reason": self.reason,
            "sides": [side_view(0), side_view(1)],
            "legal": legal,
            "seq": self.log.len(),
        })
    }

    /// The log from `from`, as `me` may see it (the other player's draws are hidden).
    pub fn events_for(&self, me: u8, from: usize) -> Vec<Event> {
        self.log.iter().skip(from).map(|e| hide(e, me)).collect()
    }
}

/// An event as `me` sees it.
pub fn hide(e: &Event, me: u8) -> Event {
    match e {
        Event::Draw { player, burned, .. } if *player != me && !*burned => Event::Draw { player: *player, uid: None, card: None, burned: false },
        other => other.clone(),
    }
}

pub fn keywords(k: u16) -> Vec<&'static str> {
    kw::ALL.iter().filter(|(b, _)| k & b != 0).map(|(_, n)| *n).collect()
}

/// The whole card list for the client: cards, leaders and the cast.
pub fn catalog() -> Value {
    json!({
        "cards": cards::CARDS.iter().map(|c| json!({
            "id": c.id, "name": c.name, "house": c.house, "kind": c.kind, "cost": c.cost, "atk": c.atk, "hp": c.hp,
            "keywords": keywords(c.keywords), "pick": c.pick, "text": c.text, "rarity": c.rarity, "token": c.token, "art": c.art,
        })).collect::<Vec<_>>(),
        "leaders": cards::LEADERS.iter().map(|l| json!({ "id": l.id, "house": l.house, "burstName": l.burst_name, "burstText": l.burst_text, "pick": l.pick, "deck": cards::starter_deck(l.id) })).collect::<Vec<_>>(),
        "rules": { "leaderHp": LEADER_HP, "maxBond": MAX_BOND, "board": BOARD, "maxHand": MAX_HAND, "burstCost": BURST_COST, "deckSize": cards::DECK_SIZE, "maxCopies": cards::MAX_COPIES },
    })
}
