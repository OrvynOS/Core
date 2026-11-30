use orvyn_arena::kizuna::bot::{self, Level};
use orvyn_arena::kizuna::cards::{self, LEADERS};
use orvyn_arena::kizuna::{Action, Event, State, Target, Unit};
use orvyn_arena::rng::Rng;

fn deck(l: &str) -> Vec<String> {
    cards::starter_deck(l).into_iter().map(String::from).collect()
}

fn game(a: &str, b: &str, seed: u64) -> State {
    State::new([a, b], [deck(a), deck(b)], seed).unwrap()
}

fn unit(uid: u32, card: &str, atk: i32, hp: i32, keywords: u16, attacks_left: u8) -> Unit {
    Unit { uid, card: card.into(), atk, hp, max_hp: hp, keywords, attacks_left, frozen: 0 }
}

#[test]
fn starter_decks_are_legal() {
    for l in LEADERS {
        let d = deck(l.id);
        assert_eq!(d.len(), cards::DECK_SIZE, "{}", l.id);
        cards::check_deck(l.id, &d).unwrap();
    }
    assert!(cards::check_deck("akane", &deck("mizuki")).is_err());
}

#[test]
fn bots_finish_every_matchup() {
    for a in LEADERS {
        for b in LEADERS {
            let mut s = game(a.id, b.id, 42);
            let mut rng = Rng::new(9);
            let mut turns = 0;
            while !s.over {
                let p = s.active;
                bot::play_turn(&mut s, p, if p == 0 { Level::Normal } else { Level::Hard }, &mut rng);
                turns += 1;
                assert!(turns < 200, "{} vs {} never ended", a.id, b.id);
            }
            assert!(matches!(s.log.last(), Some(Event::End { .. })));
        }
    }
}

#[test]
fn hard_bots_beat_easy_bots_more_often() {
    let mut hard = 0;
    let n = 24;
    for i in 0..n {
        let (a, b) = (LEADERS[i % 8].id, LEADERS[(i * 3 + 1) % 8].id);
        let mut s = game(a, b, 1000 + i as u64);
        let mut rng = Rng::new(i as u64);
        let hard_seat = (i % 2) as u8;
        while !s.over {
            let p = s.active;
            bot::play_turn(&mut s, p, if p == hard_seat { Level::Hard } else { Level::Easy }, &mut rng);
        }
        if s.winner == Some(hard_seat) {
            hard += 1;
        }
    }
    assert!(hard * 3 > n * 2, "hard won only {hard}/{n}");
}

#[test]
fn same_seed_same_game() {
    let a = game("ryuji", "gouki", 5);
    let b = game("ryuji", "gouki", 5);
    let hand = |s: &State| s.sides[0].hand.iter().map(|h| h.card.clone()).collect::<Vec<_>>();
    assert_eq!(hand(&a), hand(&b));
    assert_eq!(a.sides[1].deck, b.sides[1].deck);
}

#[test]
fn views_hide_the_other_hand() {
    let s = game("akane", "mizuki", 1);
    let v0 = s.view(0);
    assert!(v0["sides"][0]["hand"].is_array());
    assert!(v0["sides"][1]["hand"].is_null());
    assert_eq!(v0["sides"][1]["handCount"], 6);
    for e in s.events_for(0, 0) {
        if let Event::Draw { player: 1, card, .. } = e {
            assert!(card.is_none());
        }
    }
}

#[test]
fn rules_are_enforced() {
    let mut s = game("gouki", "akane", 3);
    assert!(s.act(1, &Action::EndTurn).is_err(), "not your turn");
    assert!(s.act(0, &Action::Play { uid: 9999, target: None }).is_err(), "not in hand");
    if let Some(h) = s.sides[0].hand.iter().find(|h| cards::card(&h.card).unwrap().cost > 1) {
        let uid = h.uid;
        assert!(s.act(0, &Action::Play { uid, target: None }).unwrap_err().contains("Bond"));
    }
    // a guard must be attacked first
    let mut s = game("gouki", "akane", 3);
    s.sides[0].board.push(unit(500, "grove-warden", 1, 4, cards::kw::GUARD, 0));
    s.act(0, &Action::EndTurn).unwrap();
    s.sides[1].board.push(unit(501, "cinder-kit", 2, 1, 0, 1));
    assert!(s.act(1, &Action::Attack { uid: 501, target: Target::Leader { player: 0 } }).is_err());
    s.act(1, &Action::Attack { uid: 501, target: Target::Unit { uid: 500 } }).unwrap();
    assert!(s.find_unit(501).is_none(), "the kit dies to the warden's 1 attack");
}

#[test]
fn burst_needs_a_full_gauge() {
    let mut s = game("akane", "rin", 8);
    assert!(s.act(0, &Action::Burst { target: None }).is_err());
    s.sides[0].burst = 8;
    s.sides[1].board.push(unit(700, "pebble-golem", 1, 2, cards::kw::GUARD, 0));
    let ev = s.act(0, &Action::Burst { target: None }).unwrap();
    assert!(ev.iter().any(|e| matches!(e, Event::Burst { .. })));
    assert!(s.find_unit(700).is_none());
    assert_eq!(s.sides[1].hp, 23);
    assert!(s.act(0, &Action::Burst { target: None }).is_err());
}
