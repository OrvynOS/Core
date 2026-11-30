//! Balance numbers: bot lap times per car and track, and Kizuna win rates per leader.
//! `cargo run -p orvyn-arena --release --example stats`

use orvyn_arena::ace::{self, Track, CARS, COUNTDOWN, HZ, TRACKS};
use orvyn_arena::kizuna::bot::{self, Level};
use orvyn_arena::kizuna::cards::{self, LEADERS};
use orvyn_arena::kizuna::State;
use orvyn_arena::rng::Rng;

fn main() {
    println!("Ace: seconds per lap (skill 0.8), wall hits");
    print!("{:<16}", "");
    for t in TRACKS {
        print!("{:>18}", t.id);
    }
    println!();
    for car in CARS {
        print!("{:<16}", car.id);
        for def in TRACKS {
            let t = Track::new(def);
            let (run, _) = ace::bot_run(&t, car, 0, 0.8, 11, COUNTDOWN + ace::MAX_TICKS);
            match run.finished {
                Some(f) => print!("{:>12.1}s {:>4}", f as f64 / HZ as f64 / def.laps as f64, run.wall_hits),
                None => print!("{:>18}", "DNF"),
            }
        }
        println!();
    }
    for def in TRACKS {
        println!("{} is {:.0} m a lap", def.id, Track::new(def).length);
    }

    println!("\nKizuna: wins as player 0 / player 1 over 40 games each side (normal vs normal), average turns");
    let deck = |l: &str| cards::starter_deck(l).into_iter().map(String::from).collect::<Vec<_>>();
    let mut first_wins = 0;
    let mut total = 0;
    for a in LEADERS {
        let mut wins = 0;
        let mut games = 0;
        let mut turns = 0;
        for (i, b) in LEADERS.iter().enumerate() {
            for k in 0..5u64 {
                for seat in 0..2u8 {
                    let leaders = if seat == 0 { [a.id, b.id] } else { [b.id, a.id] };
                    let mut s = State::new(leaders, [deck(leaders[0]), deck(leaders[1])], k * 31 + i as u64).unwrap();
                    let mut rng = Rng::new(k);
                    while !s.over {
                        let p = s.active;
                        bot::play_turn(&mut s, p, Level::Normal, &mut rng);
                    }
                    games += 1;
                    turns += s.turn;
                    if s.winner == Some(seat) {
                        wins += 1;
                    }
                    total += 1;
                    if s.winner == Some(0) {
                        first_wins += 1;
                    }
                }
            }
        }
        println!("{:<8} {:>5.1}% wins, {:>4.1} turns", a.id, wins as f64 * 100.0 / games as f64, turns as f64 / games as f64);
    }
    println!("first player wins {:.1}%", first_wins as f64 * 100.0 / total as f64);
}
