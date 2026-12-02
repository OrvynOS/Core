use orvyn_arena::ace::{self, Input, Track, CARS, COUNTDOWN, HZ, TRACKS};

#[test]
fn inputs_round_trip() {
    for b in 0..=255u8 {
        let i = Input::decode(b);
        let again = Input::decode(i.encode());
        assert_eq!(i, again, "byte {b}");
    }
    assert_eq!(Input::decode(ace::IDLE).steer, 0.0);
}

#[test]
fn tracks_are_clean_loops() {
    for def in TRACKS {
        let t = Track::new(def);
        assert!(t.length > 1500.0 && t.length < 4000.0, "{} is {:.0} m", def.id, t.length);
        // no part of the track comes near another part (except its neighbours)
        let n = t.samples.len();
        for i in (0..n).step_by(3) {
            for j in (0..n).step_by(3) {
                let a = t.samples[i];
                let b = t.samples[j];
                let along = (a.s - b.s).abs().min(t.length - (a.s - b.s).abs());
                if along < def.width * 8.0 {
                    continue;
                }
                let d = ((a.x - b.x).powi(2) + (a.z - b.z).powi(2)).sqrt();
                assert!(d > def.width * 2.5, "{}: {:.0} m and {:.0} m are only {d:.1} m apart", def.id, a.s, b.s);
            }
        }
    }
}

#[test]
fn every_bot_finishes_every_track() {
    for def in TRACKS {
        let t = Track::new(def);
        for (slot, car) in CARS.iter().enumerate() {
            let (run, log) = ace::bot_run(&t, car, slot % 6, 0.8, 7 + slot as u64, COUNTDOWN + ace::MAX_TICKS);
            assert!(run.finished.is_some(), "{} in {} didn't finish ({:.0} m, {} wall hits)", car.id, def.id, run.progress, run.wall_hits);
            let per_lap = run.finished.unwrap() as f64 / HZ as f64 / def.laps as f64;
            assert!(per_lap > 15.0 && per_lap < 120.0, "{} in {}: {per_lap:.1} s a lap", car.id, def.id);
            // the server's replay of the same inputs is the same race
            assert_eq!(ace::replay(&t, car, slot % 6, &log), run);
        }
    }
}

#[test]
fn better_bots_are_faster() {
    let t = Track::new(&TRACKS[1]);
    let car = &CARS[0];
    let (slow, _) = ace::bot_run(&t, car, 0, 0.1, 3, COUNTDOWN + ace::MAX_TICKS);
    let (fast, _) = ace::bot_run(&t, car, 0, 1.0, 3, COUNTDOWN + ace::MAX_TICKS);
    assert!(fast.finished.unwrap() < slow.finished.unwrap(), "fast {:?} slow {:?}", fast.finished, slow.finished);
}

#[test]
fn nobody_moves_before_the_lights() {
    let t = Track::new(&TRACKS[0]);
    let full = Input { pedal: 1, steer: 1.0, nitro: true, drift: false, reset: false }.encode();
    let mut inputs = vec![full; COUNTDOWN as usize];
    let early = ace::replay(&t, &CARS[0], 0, &inputs);
    let grid = ace::Car::on_grid(&t, &CARS[0], 0);
    assert_eq!(early.progress, grid.progress(&t));
    inputs.extend(vec![full; 60]);
    assert!(ace::replay(&t, &CARS[0], 0, &inputs).progress != grid.progress(&t));
}

#[test]
fn a_car_off_the_road_can_be_put_back() {
    let t = Track::new(&TRACKS[0]);
    let car = &CARS[0];
    let go = |steer: f64| Input { pedal: 1, steer, ..Default::default() }.encode();
    let reset = Input { reset: true, ..Default::default() }.encode();
    assert_eq!(Input::decode(reset).reset, true);
    assert_eq!(Input::decode(go(0.0)).reset, false, "no other input is a reset");
    // full lock left from the start: off the road
    let mut inputs = vec![go(-1.0); (COUNTDOWN + 4 * HZ) as usize];
    let mut c = ace::Car::on_grid(&t, car, 0);
    for (i, b) in inputs.iter().enumerate() {
        c.step(&t, Input::decode(*b), i as u32);
    }
    assert!(c.offroad || c.lateral.abs() > t.def.width / 2.0, "it left the road ({:.1} m out)", c.lateral);
    let s = c.s;
    c.step(&t, Input::decode(reset), inputs.len() as u32);
    assert_eq!((c.lateral, c.speed, c.offroad), (0.0, 0.0, false), "back on the centre line, stopped");
    assert!((c.s - s).abs() < 1.0, "where it was along the lap: no skipping ahead");
    // not again for 3 seconds
    for _ in 0..HZ {
        c.step(&t, Input::decode(go(-1.0)), inputs.len() as u32 + 1);
    }
    let before = (c.x, c.z);
    c.step(&t, Input::decode(reset), inputs.len() as u32 + HZ);
    assert!(c.speed != 0.0 || (c.x, c.z) != before, "a second reset within the cooldown does nothing");
    // the server replays a race with resets exactly
    inputs.push(reset);
    inputs.extend(vec![go(0.0); 120]);
    assert_eq!(ace::replay(&t, car, 0, &inputs), ace::replay(&t, car, 0, &inputs));
}

#[test]
fn no_winner_without_a_clear_finish() {
    let r = |f: Option<u32>, p: f64| ace::Run { finished: f, best_lap: None, progress: p, laps: 0, wall_hits: 0 };
    assert_eq!(ace::winner(&[r(None, 10.0), r(None, 900.0)]), None, "nobody finished");
    assert_eq!(ace::winner(&[r(Some(50), 0.0), r(Some(50), 0.0)]), None, "a dead heat");
    assert_eq!(ace::winner(&[r(Some(60), 0.0), r(Some(50), 0.0), r(None, 0.0)]), Some(1));
}

#[test]
fn placings_rank_finishers_then_distance() {
    let r = |f: Option<u32>, p: f64| ace::Run { finished: f, best_lap: None, progress: p, laps: 0, wall_hits: 0 };
    let runs = vec![r(None, 900.0), r(Some(5000), 0.0), r(Some(4000), 0.0), r(None, 1200.0)];
    assert_eq!(ace::placings(&runs), vec![2, 1, 3, 0]);
}

/// The browser build (WebAssembly) gives these exact finish ticks for the same bot races; checked
/// with crates/arena/scripts/parity.mjs. If physics changes, update both.
#[test]
fn native_matches_the_browser() {
    for (track, car, slot, seed, tick) in [("neon-harbor", "aurelia-gt", 0, 11, 7006), ("sakura-pass", "ronin-gtx", 3, 5, 8914), ("skyline-loop", "vanta-r", 1, 2, 9893)] {
        let t = Track::by_id(track).unwrap();
        let (run, _) = ace::bot_run(&t, ace::car(car).unwrap(), slot, 0.8, seed, COUNTDOWN + ace::MAX_TICKS);
        assert_eq!(run.finished, Some(tick), "{track} {car}");
    }
}
