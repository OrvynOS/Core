use orvyn_arena::rng::Rng;
use orvyn_arena::tcg::{self as t, Action, Rarity, State, Unit};

fn play(levels: [&str; 2], decks: [Vec<String>; 2], seed: u64) -> (State, Vec<(u8, Action)>) {
    let mut s = State::new(decks, seed).unwrap();
    let mut rng = Rng::new(seed ^ 99);
    let mut log = vec![];
    while !s.over {
        let p = s.active;
        let a = t::bot(&s, p, levels[p as usize], &mut rng);
        s.act(p, &a).unwrap();
        log.push((p, a));
        assert!(log.len() < 400, "never ended");
        for side in &s.sides {
            assert!(side.energy >= 0 && side.board.iter().all(|b| b.len() <= t::PER_NODE && b.iter().all(|u| u.power > 0)));
        }
    }
    assert!(s.round <= t::ROUNDS);
    (s, log)
}

fn place(s: &mut State, p: usize, node: usize, uid: u32, card: &str, power: i32) {
    s.sides[p].board[node].push(Unit { uid, card: card.into(), power, moved: false });
}

/// Give the active player a card and the energy for it, and play it.
fn cast(s: &mut State, card: &str, node: usize) {
    let p = s.active;
    let uid = 900 + s.sides[p as usize].played;
    s.sides[p as usize].hand.push((uid, card.into()));
    s.sides[p as usize].energy = 10;
    s.act(p, &Action::Play { uid, node }).unwrap();
}

#[test]
fn decks_are_checked() {
    t::check_deck(&t::starter(), None).unwrap();
    for l in ["easy", "normal", "hard"] {
        t::check_deck(&t::bot_deck(l), None).unwrap();
    }
    let mut d = t::starter();
    d[0] = "titan-airframe".into();
    t::check_deck(&d, None).unwrap();
    assert!(t::check_deck(&d, Some(&|id| if id == "titan-airframe" { 0 } else { 2 })).unwrap_err().contains("don't have"));
    d[2] = "titan-airframe".into();
    assert!(t::check_deck(&d, None).unwrap_err().contains("At most 1"));
    assert!(t::check_deck(&d[1..], None).is_err());
}

#[test]
fn a_match_replays_from_its_seed_and_actions() {
    let d = || [t::bot_deck("normal"), t::bot_deck("hard")];
    for seed in 0..10 {
        let (end, log) = play(["normal", "hard"], d(), seed);
        let mut again = State::new(d(), seed).unwrap();
        log.iter().for_each(|(p, a)| again.act(*p, a).unwrap());
        assert_eq!(again.view(Some(0)), end.view(Some(0)));
        assert!(again.act(0, &Action::EndTurn).is_err(), "over is over");
    }
}

#[test]
fn neither_seat_nor_going_first_decides_it_and_skill_does() {
    let n = 300;
    let (mut seat0, mut opener, mut decided) = (0, 0, 0);
    for seed in 0..n {
        let first = State::new([t::starter(), t::starter()], seed).unwrap().active;
        let (s, _) = play(["normal"; 2], [t::starter(), t::starter()], seed);
        if let Some(w) = s.winner {
            decided += 1;
            seat0 += i32::from(w == 0);
            opener += i32::from(w == first);
        }
    }
    println!("decided {decided}/{n}, seat 0 {seat0}, opener {opener}");
    for x in [seat0, opener] {
        assert!(x * 100 > decided * 40 && x * 100 < decided * 60, "{x} of {decided}");
    }
    let mut hard = 0;
    for seed in 0..60 {
        let seat = (seed % 2) as usize;
        let mut l = ["easy"; 2];
        l[seat] = "hard";
        hard += i32::from(play(l, [t::starter(), t::starter()], seed).0.winner == Some(seat as u8));
    }
    assert!(hard > 45, "hard beat easy only {hard}/60 with the same deck");
}

#[test]
fn turns_go_a_b_b_a_and_rounds_score() {
    let mut s = State::new([t::starter(), t::starter()], 1).unwrap();
    let a = s.active;
    let order: Vec<u8> = (0..4).map(|_| { let p = s.active; s.act(p, &Action::EndTurn).unwrap(); p }).collect();
    assert_eq!(order, [a, 1 - a, 1 - a, a]);
    assert_eq!(s.sides[0].signal + s.sides[1].signal, 0, "empty nodes are tied");
    place(&mut s, 0, 2, 800, "foundry", 5);
    place(&mut s, 1, 2, 801, "courier", 3);
    place(&mut s, 1, 0, 802, "foundry", 3);
    for _ in 0..2 {
        let p = s.active;
        s.act(p, &Action::EndTurn).unwrap();
    }
    assert_eq!((s.sides[0].signal, s.sides[1].signal), (3, 1));
    assert_eq!((s.sides[0].board[2][0].power, s.sides[1].board[2][0].power), (8, 3), "only the holder grows");
}

#[test]
fn cards_do_what_they_say() {
    let fresh = || State::new([t::starter(), t::starter()], 4).unwrap();
    let mut s = fresh();
    let (me, foe) = (s.active as usize, 1 - s.active as usize);
    place(&mut s, foe, 1, 800, "courier", 4);
    place(&mut s, foe, 1, 801, "patch", 2);
    cast(&mut s, "static-shock", 1);
    assert_eq!(s.sides[foe].board[1].iter().map(|u| u.power).collect::<Vec<_>>(), [1, 2], "only the strongest");
    cast(&mut s, "signal-jam", 1);
    assert!(s.sides[foe].board[1].is_empty(), "0 power is gone");

    let mut s = fresh();
    place(&mut s, foe, 2, 800, "courier", 4);
    cast(&mut s, "crosswind", 2);
    assert_eq!((s.sides[foe].board[2].len(), s.sides[foe].board[1].len()), (0, 1), "pushed outward");
    cast(&mut s, "crosswind", 1);
    cast(&mut s, "crosswind", 0);
    assert_eq!(s.sides[foe].board[0].len(), 1, "nowhere further to go");

    let mut s = fresh();
    cast(&mut s, "sentry", 3);
    assert_eq!(s.sides[me].board[3][0].power, 4, "alone");
    place(&mut s, foe, 3, 800, "titan-airframe", 14);
    cast(&mut s, "night-watch", 3);
    assert_eq!(s.sides[me].board[3][1].power, 6, "behind");
    let mut s = fresh();
    place(&mut s, me, 3, 800, "courier", 3);
    cast(&mut s, "field-medic", 3);
    assert_eq!(s.sides[me].board[3].iter().map(|u| u.power).collect::<Vec<_>>(), [5, 2], "others, not itself");
}

#[test]
fn only_legal_moves_and_nothing_hidden_leaks() {
    let mut s = State::new([t::starter(), t::starter()], 2).unwrap();
    let (p, me) = (s.active, s.active as usize);
    assert!(s.act(1 - p, &Action::EndTurn).is_err());
    assert!(s.act(p, &Action::Play { uid: 9999, node: 0 }).is_err());
    s.sides[me].hand.push((900, "titan-airframe".into()));
    assert!(s.act(p, &Action::Play { uid: 900, node: 0 }).is_err(), "too expensive");
    place(&mut s, me, 0, 801, "scout-wing", 1);
    place(&mut s, me, 0, 802, "patch", 2);
    assert!(s.act(p, &Action::Move { uid: 801, node: 2 }).is_err(), "one node at a time");
    assert!(s.act(p, &Action::Move { uid: 801, node: usize::MAX }).is_err());
    assert!(s.act(p, &Action::Move { uid: 802, node: 1 }).is_err(), "agents don't move");
    s.act(p, &Action::Move { uid: 801, node: 1 }).unwrap();
    assert!(s.act(p, &Action::Move { uid: 801, node: 2 }).is_err(), "once a turn");
    for viewer in [Some(1 - p), None] {
        let v = s.view(viewer);
        assert!(v["sides"][me]["hand"].is_null() && v["sides"][me]["deck"].is_number());
        assert_eq!(v["legal"], serde_json::json!([]));
    }
}

#[test]
fn capsules_match_the_published_odds() {
    let mut rng = Rng::new(5);
    let n = 40_000;
    let mut seen = [0u32; 4];
    for _ in 0..n {
        // nobody has anything, so nothing is used up before the first card
        let c = t::capsule(0, &|_| 0, |k| rng.below(k));
        assert_eq!(c.len(), t::CAPSULE_CARDS);
        assert!(c[4].rarity != Rarity::Common, "the last is rare or better");
        c[..4].iter().for_each(|x| seen[x.rarity as usize] += 1);
    }
    for (i, (r, per)) in t::ODDS.iter().enumerate() {
        let got = seen[i] as f64 * 1000.0 / (n * 4) as f64;
        assert!((got - *per as f64).abs() < 4.0, "{r:?}: {got:.1} per thousand, published {per}");
    }
    for _ in 0..500 {
        assert!(t::capsule(t::PITY - 1, &|_| 0, |k| rng.below(k)).iter().any(|c| matches!(c.rarity, Rarity::Epic | Rarity::Legendary)), "the guarantee");
    }
}

/// From the starter cards to everything: never a copy that can't be used, and never stuck.
#[test]
fn every_card_in_a_capsule_is_useful_until_the_collection_is_complete() {
    for seed in 0..30 {
        let mut rng = Rng::new(seed);
        let mut have = std::collections::HashMap::<String, u32>::new();
        t::starter().into_iter().for_each(|id| *have.entry(id).or_default() += 1);
        let (mut opened, mut core) = (0, 0);
        loop {
            let left = t::missing(&|id| have.get(id).copied().unwrap_or(0));
            assert_eq!(t::capsule_cost(left) == 0, left == 0);
            if left == 0 {
                break;
            }
            core += t::capsule_cost(left);
            let got = t::capsule(0, &|id| have.get(id).copied().unwrap_or(0), |k| rng.below(k));
            assert_eq!(got.len(), left.min(t::CAPSULE_CARDS));
            for c in got {
                let n = have.entry(c.id.into()).or_default();
                *n += 1;
                assert!(*n <= t::max_copies(c), "a useless {}", c.id);
            }
            opened += 1;
            assert!(opened < 20, "stuck");
        }
        assert!(core <= t::CAPSULE_COST * opened);
    }
    assert_eq!((t::capsule_cost(5), t::capsule_cost(40), t::capsule_cost(1), t::capsule_cost(3)), (33, 33, 7, 20));
}
