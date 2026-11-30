//! Kizuna's cards: four houses and a few neutral cards, all data.

use serde::Serialize;

pub mod kw {
    pub const SWIFT: u16 = 1;
    pub const GUARD: u16 = 2;
    pub const PIERCE: u16 = 4;
    pub const SHIELD: u16 = 8;
    pub const DRAIN: u16 = 16;
    pub const TWIN: u16 = 32;
    pub const STEALTH: u16 = 64;
    pub const ALL: &[(u16, &str)] = &[(SWIFT, "swift"), (GUARD, "guard"), (PIERCE, "pierce"), (SHIELD, "shield"), (DRAIN, "drain"), (TWIN, "twin"), (STEALTH, "stealth")];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Unit,
    Art,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum When {
    Play,
    Death,
    Attack,
    TurnStart,
    TurnEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Cond {
    Always,
    /// you control another unit of the same house (the bond)
    Linked,
}

/// What a card's one chosen target may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Pick {
    AnyUnit,
    EnemyUnit,
    AllyUnit,
    /// a unit or a leader
    Any,
    /// an enemy unit or the enemy leader
    EnemyAny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Tg {
    Chosen,
    This,
    EnemyLeader,
    OwnLeader,
    AllEnemyUnits,
    AllAllyUnits,
    OtherAllyUnits,
    AllUnits,
    RandomEnemyUnit,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "do", rename_all = "camelCase")]
pub enum Effect {
    Damage { to: Tg, n: i32 },
    Heal { to: Tg, n: i32 },
    Draw { n: u8 },
    Buff { to: Tg, atk: i32, hp: i32 },
    Destroy { to: Tg },
    Freeze { to: Tg },
    Summon { card: &'static str, n: u8 },
    Bounce { to: Tg },
    /// return every enemy unit costing at most `cost` to its owner's hand
    BounceCheap { cost: i32 },
    GainBond { n: i32 },
    Give { to: Tg, keywords: u16 },
    /// the unit may attack again this turn (and right away)
    Ready { to: Tg },
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Ability {
    pub when: When,
    pub cond: Cond,
    pub effect: Effect,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct CardDef {
    pub id: &'static str,
    pub name: &'static str,
    /// ember, tide, gale, terra or neutral
    pub house: &'static str,
    pub kind: Kind,
    pub cost: i32,
    pub atk: i32,
    pub hp: i32,
    pub keywords: u16,
    pub pick: Option<Pick>,
    pub abilities: &'static [Ability],
    pub text: &'static str,
    pub rarity: &'static str,
    /// Tokens are made by other cards and can't go in a deck.
    pub token: bool,
    /// What the art generator draws.
    pub art: &'static str,
}

const fn ab(when: When, effect: Effect) -> Ability {
    Ability { when, cond: Cond::Always, effect }
}
const fn linked(when: When, effect: Effect) -> Ability {
    Ability { when, cond: Cond::Linked, effect }
}

use kw::*;
use Effect::*;
use Tg::*;
use When::*;

macro_rules! unit {
    ($id:expr, $name:expr, $house:expr, $cost:expr, $atk:expr, $hp:expr, $kw:expr, $pick:expr, [$($a:expr),*], $text:expr, $rar:expr, $art:expr) => {
        CardDef { id: $id, name: $name, house: $house, kind: Kind::Unit, cost: $cost, atk: $atk, hp: $hp, keywords: $kw, pick: $pick, abilities: &[$($a),*], text: $text, rarity: $rar, token: false, art: $art }
    };
}
macro_rules! art {
    ($id:expr, $name:expr, $house:expr, $cost:expr, $pick:expr, [$($a:expr),*], $text:expr, $rar:expr, $art:expr) => {
        CardDef { id: $id, name: $name, house: $house, kind: Kind::Art, cost: $cost, atk: 0, hp: 0, keywords: 0, pick: $pick, abilities: &[$($a),*], text: $text, rarity: $rar, token: false, art: $art }
    };
}

pub const CARDS: &[CardDef] = &[
    // ---- Ember: burn and rush ----
    unit!("cinder-kit", "Cinder Kit", "ember", 1, 2, 2, 0, None, [], "", "common", "a tiny fox made of glowing embers, sparks trailing from its tail"),
    unit!("flarecaller-ito", "Flarecaller Ito", "ember", 2, 2, 2, 0, Some(Pick::Any), [ab(Play, Damage { to: Chosen, n: 1 })], "Play: deal 1 damage.", "common", "young fire mage boy in a red haori, a small flame dancing on his fingertip"),
    unit!("ash-dancer", "Ash Dancer", "ember", 2, 3, 1, PIERCE, None, [], "", "common", "masked dancer with twin fans trailing ash and embers, red and black outfit"),
    unit!("blazing-ronin", "Blazing Ronin", "ember", 3, 3, 2, SWIFT, None, [linked(Play, Buff { to: This, atk: 1, hp: 1 })], "Linked: +1/+1.", "common", "wandering samurai with a burning katana, tattered red cloak, mid-dash"),
    unit!("crimson-vanguard", "Crimson Vanguard", "ember", 4, 4, 4, PIERCE, None, [linked(Play, Damage { to: EnemyLeader, n: 2 })], "Linked: deal 2 damage to the enemy leader.", "rare", "armoured knight in crimson plate with a flaming lance charging forward"),
    unit!("kurenai-phoenix", "Kurenai, Phoenix Idol", "ember", 5, 4, 3, SWIFT, None, [ab(Death, Damage { to: EnemyLeader, n: 3 })], "Death: deal 3 damage to the enemy leader.", "epic", "idol singer with phoenix-feather wings of fire, red and gold stage outfit, microphone raised"),
    unit!("inferno-wyrm", "Inferno Wyrm", "ember", 6, 6, 6, 0, None, [ab(Play, Damage { to: AllEnemyUnits, n: 2 })], "Play: deal 2 damage to all enemy units.", "legendary", "huge serpentine dragon wreathed in flame coiling around a volcanic peak"),
    art!("flare-lance", "Flare Lance", "ember", 2, Some(Pick::Any), [ab(Play, Damage { to: Chosen, n: 3 })], "Deal 3 damage.", "common", "a spear of white-hot fire streaking across a night sky"),
    art!("scorching-wave", "Scorching Wave", "ember", 4, None, [ab(Play, Damage { to: AllEnemyUnits, n: 2 })], "Deal 2 damage to all enemy units.", "rare", "a towering wave of fire rolling over a battlefield"),
    // ---- Tide: control and patience ----
    unit!("tidepool-sprite", "Tidepool Sprite", "tide", 1, 1, 3, 0, None, [ab(Play, Heal { to: OwnLeader, n: 2 })], "Play: heal your leader 2.", "common", "small water spirit girl sitting in a tide pool, translucent blue hair"),
    unit!("mist-scholar", "Mist Scholar", "tide", 2, 2, 3, 0, None, [ab(Play, Draw { n: 1 }), linked(Play, Draw { n: 1 })], "Play: draw 1. Linked: draw 1 more.", "common", "bookish young scholar with misty blue robes reading a glowing scroll"),
    unit!("coral-sentinel", "Coral Sentinel", "tide", 3, 2, 5, GUARD, None, [], "", "common", "guardian made of living coral holding a great shell shield"),
    unit!("riptide-duelist", "Riptide Duelist", "tide", 3, 3, 3, 0, Some(Pick::EnemyUnit), [ab(Play, Freeze { to: Chosen })], "Play: freeze an enemy unit.", "common", "fencer in a navy coat with a rapier made of flowing water"),
    unit!("moonwell-priestess", "Moonwell Priestess", "tide", 4, 3, 6, 0, None, [ab(TurnEnd, Heal { to: OwnLeader, n: 2 })], "End of your turn: heal your leader 2.", "rare", "priestess standing in a moonlit pool, silver robes, crescent staff"),
    unit!("abyss-leviathan", "Abyss Leviathan", "tide", 7, 6, 8, 0, None, [ab(Play, Freeze { to: AllEnemyUnits })], "Play: freeze all enemy units.", "legendary", "colossal sea serpent rising from a dark ocean under a full moon"),
    art!("undertow", "Undertow", "tide", 2, Some(Pick::EnemyUnit), [ab(Play, Bounce { to: Chosen })], "Return an enemy unit to its owner's hand.", "common", "a swirling whirlpool dragging a warrior beneath dark water"),
    art!("tidal-insight", "Tidal Insight", "tide", 2, None, [ab(Play, Draw { n: 2 })], "Draw 2.", "common", "glowing tide lines forming runes on wet sand at dawn"),
    art!("healing-rain", "Healing Rain", "tide", 3, None, [ab(Play, Heal { to: OwnLeader, n: 6 })], "Heal your leader 6.", "rare", "soft blue rain falling over a quiet shrine courtyard"),
    // ---- Gale: speed and tempo ----
    unit!("breeze-runner", "Breeze Runner", "gale", 1, 1, 1, SWIFT, None, [linked(Play, Buff { to: This, atk: 1, hp: 0 })], "Linked: +1/+0.", "common", "nimble messenger girl with wind swirling around her sneakers"),
    unit!("kite-archer", "Kite Archer", "gale", 2, 2, 1, 0, Some(Pick::EnemyUnit), [ab(Play, Damage { to: Chosen, n: 1 })], "Play: deal 1 damage to an enemy unit.", "common", "archer riding a large paper kite, drawing a bow in the wind"),
    unit!("gust-courier", "Gust Courier", "gale", 2, 3, 2, SWIFT, None, [], "", "common", "courier on a hoverboard leaving streaks of wind, satchel flying"),
    unit!("hien-twin-blade", "Hien, Twin Blade", "gale", 3, 2, 3, TWIN, None, [], "", "rare", "young swordsman with two short blades, light green scarf flowing"),
    unit!("storm-falcon", "Storm Falcon", "gale", 4, 3, 3, SWIFT | PIERCE, None, [], "", "rare", "great falcon of crackling storm clouds diving with lightning"),
    unit!("skyrend-tengu", "Skyrend Tengu", "gale", 5, 4, 4, TWIN, None, [], "", "epic", "tengu warrior with black feathered wings and a long-nosed red mask, staff raised"),
    unit!("tempest-dragon", "Tempest Dragon", "gale", 7, 6, 6, SWIFT, Some(Pick::EnemyUnit), [ab(Play, Bounce { to: Chosen })], "Play: return an enemy unit to its owner's hand.", "legendary", "pale green dragon riding a hurricane above the clouds"),
    art!("second-wind", "Second Wind", "gale", 1, Some(Pick::AllyUnit), [ab(Play, Ready { to: Chosen }), ab(Play, Buff { to: Chosen, atk: 1, hp: 0 })], "An ally unit gets +1/+0 and can attack again.", "common", "a fallen warrior rising as a gust of wind lifts them"),
    art!("cyclone", "Cyclone", "gale", 4, None, [ab(Play, Damage { to: AllEnemyUnits, n: 1 }), ab(Play, Draw { n: 1 })], "Deal 1 damage to all enemy units. Draw 1.", "common", "a white cyclone tearing through a bamboo forest"),
    // ---- Terra: walls and growth ----
    unit!("pebble-golem", "Pebble Golem", "terra", 1, 1, 2, GUARD, None, [], "", "common", "small round golem made of river stones with moss on its head"),
    unit!("grove-warden", "Grove Warden", "terra", 2, 1, 4, GUARD, None, [], "", "common", "forest guardian in bark armour with a wooden tower shield"),
    unit!("stonefist-monk", "Stonefist Monk", "terra", 3, 3, 4, 0, None, [linked(Play, Buff { to: This, atk: 1, hp: 1 })], "Linked: +1/+1.", "common", "monk with stone gauntlets in a fighting stance on a mountain ledge"),
    unit!("root-shaman", "Root Shaman", "terra", 3, 2, 3, 0, Some(Pick::AllyUnit), [ab(Play, Buff { to: Chosen, atk: 2, hp: 2 })], "Play: give an ally unit +2/+2.", "common", "old shaman with roots growing from her staff, glowing amber eyes"),
    unit!("iron-oath-knight", "Iron Oath Knight", "terra", 4, 2, 6, GUARD | SHIELD, None, [], "", "rare", "knight in heavy bronze armour planting a greatshield into the ground"),
    unit!("mountain-titan", "Mountain Titan", "terra", 6, 5, 7, GUARD, None, [], "", "epic", "giant made of a living mountain with trees on its shoulders"),
    unit!("ancient-treant", "Ancient Treant", "terra", 8, 8, 8, 0, None, [ab(Play, Buff { to: OtherAllyUnits, atk: 1, hp: 1 })], "Play: give your other units +1/+1.", "legendary", "ancient tree spirit with a face in its trunk and glowing leaves"),
    art!("bulwark", "Bulwark", "terra", 1, Some(Pick::AllyUnit), [ab(Play, Give { to: Chosen, keywords: SHIELD }), ab(Play, Buff { to: Chosen, atk: 0, hp: 2 })], "An ally unit gets Shield and +0/+2.", "common", "a glowing wall of stone rising in front of a warrior"),
    art!("earthquake", "Earthquake", "terra", 5, None, [ab(Play, Damage { to: AllUnits, n: 3 })], "Deal 3 damage to every unit.", "rare", "the ground splitting open across a battlefield, rocks flying"),
    // ---- Neutral ----
    unit!("spirit-fox", "Spirit Fox", "neutral", 2, 2, 2, STEALTH, None, [], "", "common", "white fox spirit with blue flames on its tails, half hidden in mist"),
    unit!("wandering-merchant", "Wandering Merchant", "neutral", 3, 2, 3, 0, None, [ab(Play, Draw { n: 1 })], "Play: draw 1.", "common", "travelling merchant with a huge backpack full of curious wares, friendly smile"),
    unit!("shrine-guardian", "Shrine Guardian", "neutral", 3, 2, 4, GUARD | DRAIN, None, [], "", "common", "stone komainu lion-dog statue come to life at a shrine gate"),
    unit!("moonblade-assassin", "Moonblade Assassin", "neutral", 4, 4, 2, STEALTH | PIERCE, None, [], "", "rare", "assassin in a dark hood with a crescent blade under moonlight on rooftops"),
    art!("kizuna-spark", "Kizuna Spark", "neutral", 0, None, [ab(Play, GainBond { n: 1 })], "Gain 1 Bond this turn.", "common", "two hands linking with a spark of light between them"),
    art!("banish", "Banish", "neutral", 5, Some(Pick::AnyUnit), [ab(Play, Destroy { to: Chosen })], "Destroy a unit.", "rare", "a paper talisman burning with white light sealing a shadow away"),
    // ---- Tokens ----
    CardDef { id: "stone-bulwark", name: "Stone Bulwark", house: "terra", kind: Kind::Unit, cost: 0, atk: 0, hp: 5, keywords: GUARD, pick: None, abilities: &[], text: "", rarity: "token", token: true, art: "a carved stone wall with glowing runes" },
];

pub fn card(id: &str) -> Option<&'static CardDef> {
    CARDS.iter().find(|c| c.id == id)
}

/// A leader: one of the cast, its house, and the Burst it unleashes once the gauge is full.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Leader {
    pub id: &'static str,
    pub house: &'static str,
    pub burst_name: &'static str,
    pub burst_text: &'static str,
    pub pick: Option<Pick>,
    pub burst: &'static [Effect],
}

pub const LEADERS: &[Leader] = &[
    Leader { id: "akane", house: "ember", burst_name: "Crimson Overdrive", burst_text: "Deal 3 damage to all enemy units and 2 to the enemy leader.", pick: None, burst: &[Damage { to: AllEnemyUnits, n: 3 }, Damage { to: EnemyLeader, n: 2 }] },
    Leader { id: "ryuji", house: "ember", burst_name: "Dragon Fang", burst_text: "Deal 8 damage.", pick: Some(Pick::Any), burst: &[Damage { to: Chosen, n: 8 }] },
    Leader { id: "mizuki", house: "tide", burst_name: "Moonlit Tide", burst_text: "Heal your leader 8 and draw 2.", pick: None, burst: &[Heal { to: OwnLeader, n: 8 }, Draw { n: 2 }] },
    Leader { id: "shion", house: "tide", burst_name: "Abyssal Lock", burst_text: "Freeze all enemy units. Draw 2.", pick: None, burst: &[Freeze { to: AllEnemyUnits }, Draw { n: 2 }] },
    Leader { id: "hayate", house: "gale", burst_name: "Tempest Step", burst_text: "Your units get +2/+0 and can attack again.", pick: None, burst: &[Buff { to: AllAllyUnits, atk: 2, hp: 0 }, Ready { to: AllAllyUnits }] },
    Leader { id: "sora", house: "gale", burst_name: "Skybreak", burst_text: "Return every enemy unit costing 3 or less to its owner's hand. Draw 1.", pick: None, burst: &[BounceCheap { cost: 3 }, Draw { n: 1 }] },
    Leader { id: "gouki", house: "terra", burst_name: "Titan Wall", burst_text: "Summon two 0/5 Stone Bulwarks with Guard.", pick: None, burst: &[Summon { card: "stone-bulwark", n: 2 }] },
    Leader { id: "rin", house: "terra", burst_name: "Earthsong", burst_text: "Your units get +1/+2.", pick: None, burst: &[Buff { to: AllAllyUnits, atk: 1, hp: 2 }] },
];

pub fn leader(id: &str) -> Option<&'static Leader> {
    LEADERS.iter().find(|l| l.id == id)
}

pub const DECK_SIZE: usize = 30;
pub const MAX_COPIES: usize = 3;

/// The ready-made deck for a leader: three of each house card, plus neutrals.
pub fn starter_deck(leader_id: &str) -> Vec<&'static str> {
    let Some(l) = leader(leader_id) else { return vec![] };
    let mut deck = Vec::with_capacity(DECK_SIZE);
    for c in CARDS.iter().filter(|c| c.house == l.house && !c.token) {
        for _ in 0..MAX_COPIES {
            deck.push(c.id);
        }
    }
    for id in ["wandering-merchant", "shrine-guardian", "kizuna-spark"] {
        if deck.len() < DECK_SIZE {
            deck.push(id);
        }
    }
    deck.truncate(DECK_SIZE);
    deck
}

/// Why a deck can't be played with this leader, if it can't.
pub fn check_deck(leader_id: &str, deck: &[String]) -> Result<(), String> {
    let l = leader(leader_id).ok_or("Pick a leader.")?;
    if deck.len() != DECK_SIZE {
        return Err(format!("A deck is exactly {DECK_SIZE} cards (this one has {}).", deck.len()));
    }
    let mut counts = std::collections::HashMap::new();
    for id in deck {
        let c = card(id).ok_or_else(|| format!("There's no card called {id}."))?;
        if c.token {
            return Err(format!("{} can't go in a deck.", c.name));
        }
        if c.house != l.house && c.house != "neutral" {
            return Err(format!("{} is a {} card; this leader plays {} and neutral cards.", c.name, c.house, l.house));
        }
        let n = counts.entry(id.as_str()).or_insert(0usize);
        *n += 1;
        if *n > MAX_COPIES {
            return Err(format!("At most {MAX_COPIES} copies of {}.", c.name));
        }
    }
    Ok(())
}
