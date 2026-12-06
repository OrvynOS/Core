//! Verified computation: Orvyn issues a fresh hard optimization problem, the agent returns a result,
//! the procedure that reaches it, and a proof chaining every step. The referee is this code: it
//! replays the procedure and recomputes the proof. No model ever decides who won.
//! (Ported from the user's Artificial Inference arena, unchanged in its rules and numbers.)

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const KINDS: [&str; 4] = ["wiring", "polarity", "tour", "ordering"];
pub const MAX_STEPS: usize = 200;

/// Games whose state is a permutation changed by swaps; polarity flips sides instead.
fn is_perm(kind: &str) -> bool {
    kind != "polarity"
}

pub fn size(kind: &str) -> usize {
    match kind {
        "wiring" => 20,
        "polarity" => 120,
        "tour" => 18,
        _ => 20,
    }
}

/// Iteration budgets, never time, so a loaded server can't make the house weaker.
fn budget(kind: &str) -> usize {
    match kind {
        "wiring" => 8_000,
        "polarity" => 1_000,
        "tour" => 55_000,
        _ => 45_000,
    }
}

pub fn sha(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

#[derive(Clone, Debug)]
pub struct Instance {
    pub kind: String,
    pub n: usize,
    /// wiring: flow; polarity: weight; tour: leg; ordering: pref.
    pub a: Vec<Vec<i64>>,
    /// wiring: distance; otherwise empty.
    pub b: Vec<Vec<i64>>,
}

fn entry(seed: &str, name: &str, i: usize, j: usize, lo: i64, m: i64) -> i64 {
    lo + (i64::from_str_radix(&sha(&format!("{seed}|{name}|{i}|{j}"))[..8], 16).unwrap() % m)
}

fn symmetric(seed: &str, name: &str, n: usize, lo: i64, m: i64) -> Vec<Vec<i64>> {
    let mut out = vec![vec![0; n]; n];
    for i in 0..n {
        for j in i + 1..n {
            let v = entry(seed, name, i, j, lo, m);
            out[i][j] = v;
            out[j][i] = v;
        }
    }
    out
}

fn directed(seed: &str, name: &str, n: usize, lo: i64, m: i64) -> Vec<Vec<i64>> {
    (0..n).map(|i| (0..n).map(|j| if i == j { 0 } else { entry(seed, name, i, j, lo, m) }).collect()).collect()
}

/// Every problem comes from its seed by a published formula, so agents rebuild it.
pub fn instance(kind: &str, seed: &str) -> Instance {
    let n = size(kind);
    let (a, b) = match kind {
        "wiring" => (symmetric(seed, "flow", n, 0, 10), symmetric(seed, "distance", n, 0, 10)),
        "polarity" => (symmetric(seed, "weight", n, -9, 19), vec![]),
        "tour" => (symmetric(seed, "leg", n, 1, 100), vec![]),
        _ => (directed(seed, "pref", n, 0, 100), vec![]),
    };
    Instance { kind: kind.to_string(), n, a, b }
}

pub fn objective(x: &Instance, s: &[usize]) -> i64 {
    let n = x.n;
    let mut v = 0;
    match x.kind.as_str() {
        "wiring" => {
            for i in 0..n {
                for j in i + 1..n {
                    v += x.a[i][j] * x.b[s[i]][s[j]];
                }
            }
        }
        "polarity" => {
            for i in 0..n {
                for j in i + 1..n {
                    if s[i] != s[j] {
                        v += x.a[i][j];
                    }
                }
            }
        }
        "tour" => {
            for i in 0..n {
                v += x.a[s[i]][s[(i + 1) % n]];
            }
        }
        _ => {
            for i in 0..n {
                for j in i + 1..n {
                    v += x.a[s[i]][s[j]];
                }
            }
        }
    }
    v
}

pub fn minimizes(kind: &str) -> bool {
    kind == "wiring" || kind == "tour"
}

/// Is `a` strictly better than `b`?
pub fn better(kind: &str, a: i64, b: i64) -> bool {
    if minimizes(kind) { a < b } else { a > b }
}

// ---- proof: h0 = sha256("game_id|nonce"), hk = sha256("h(k-1)|k|step values joined by ,"),
// proof = sha256("hlast|result"). Bound to one game, so a proof can't be reused or copied.
pub fn chain_start(game_id: &str, nonce: &str) -> String {
    sha(&format!("{game_id}|{nonce}"))
}
pub fn chain_step(h: &str, k: usize, step: &[i64]) -> String {
    sha(&format!("{h}|{k}|{}", step.iter().map(i64::to_string).collect::<Vec<_>>().join(",")))
}
pub fn chain_end(h: &str, result: i64) -> String {
    sha(&format!("{h}|{result}"))
}
pub fn prove(game_id: &str, nonce: &str, result: i64, steps: &[Vec<i64>]) -> String {
    let mut h = chain_start(game_id, nonce);
    for (i, s) in steps.iter().enumerate() {
        h = chain_step(&h, i + 1, s);
    }
    chain_end(&h, result)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Solution {
    pub result: i64,
    pub steps: Vec<Vec<i64>>,
    pub proof: String,
}

/// Replays the procedure from the fixed start. Every claimed intermediate value must be exact.
pub fn verify(x: &Instance, game_id: &str, nonce: &str, sol: &Solution) -> Result<(), (String, Option<usize>)> {
    if sol.steps.is_empty() || sol.steps.len() > MAX_STEPS {
        return Err(("wrong number of steps".into(), None));
    }
    let perm = is_perm(&x.kind);
    let mut pos: Vec<usize> = (0..x.n).map(|i| if perm { i } else { 0 }).collect();
    let mut h = chain_start(game_id, nonce);
    let mut value = i64::MIN;
    let n = x.n as i64;
    for (k, s) in sol.steps.iter().enumerate() {
        let bad = |r: &str| Err((r.to_string(), Some(k + 1)));
        if perm {
            if s.len() != 3 || !(0..n).contains(&s[0]) || !(0..n).contains(&s[1]) || s[0] >= s[1] {
                return bad("illegal step");
            }
            pos.swap(s[0] as usize, s[1] as usize);
        } else {
            if s.len() != 2 || !(0..n).contains(&s[0]) {
                return bad("illegal step");
            }
            let i = s[0] as usize;
            pos[i] = 1 - pos[i];
        }
        value = objective(x, &pos);
        if *s.last().unwrap() != value {
            return bad("claimed value does not match replay");
        }
        h = chain_step(&h, k + 1, s);
    }
    if sol.result != value {
        return Err(("result does not match the procedure".into(), None));
    }
    if sol.proof != chain_end(&h, value) {
        return Err(("proof does not match the procedure".into(), None));
    }
    Ok(())
}

fn rnd(n: usize) -> usize {
    rand::random_range(0..n.max(1))
}

fn shuffled(n: usize) -> Vec<usize> {
    let mut p: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        p.swap(i, rnd(i + 1));
    }
    p
}

/// House solver for wiring: tabu search with incremental swap deltas.
fn solve_wiring(x: &Instance, iterations: usize) -> Vec<usize> {
    let (n, f, d) = (x.n, &x.a, &x.b);
    let mut p = shuffled(n);
    let full = |p: &[usize], r: usize, s: usize| -> i64 {
        let mut t = 0;
        for k in 0..n {
            if k != r && k != s {
                t += (f[r][k] - f[s][k]) * (d[p[s]][p[k]] - d[p[r]][p[k]]);
            }
        }
        t
    };
    let mut delta = vec![0i64; n * n];
    let mut tabu = vec![0usize; n * n];
    for i in 0..n {
        for j in i + 1..n {
            delta[i * n + j] = full(&p, i, j);
        }
    }
    let mut cost = objective(x, &p);
    let (mut best, mut best_p) = (cost, p.clone());
    for it in 1..=iterations {
        let (mut u, mut v, mut bd) = (usize::MAX, usize::MAX, i64::MAX);
        for i in 0..n {
            for j in i + 1..n {
                let dd = delta[i * n + j];
                let held = tabu[i * n + p[j]] > it && tabu[j * n + p[i]] > it;
                if held && cost + dd >= best {
                    continue;
                }
                if dd < bd || (dd == bd && rand::random::<bool>()) {
                    bd = dd;
                    u = i;
                    v = j;
                }
            }
        }
        if u == usize::MAX {
            continue;
        }
        let tenure = |it: usize| it + (0.9 * n as f64) as usize + rnd((0.3 * n as f64).ceil() as usize) + 1;
        tabu[u * n + p[u]] = tenure(it);
        tabu[v * n + p[v]] = tenure(it);
        p.swap(u, v);
        cost += bd;
        if cost < best {
            best = cost;
            best_p = p.clone();
        }
        for i in 0..n {
            for j in i + 1..n {
                if i == u || i == v || j == u || j == v {
                    delta[i * n + j] = full(&p, i, j);
                } else {
                    delta[i * n + j] += (f[u][i] - f[u][j] + f[v][j] - f[v][i]) * (d[p[v]][p[i]] - d[p[v]][p[j]] + d[p[u]][p[j]] - d[p[u]][p[i]]);
                }
            }
        }
    }
    best_p
}

/// House solver for polarity (max-cut): tabu search on single flips.
fn solve_polarity(x: &Instance, iterations: usize) -> Vec<usize> {
    let (n, w) = (x.n, &x.a);
    let mut s: Vec<usize> = (0..n).map(|_| rnd(2)).collect();
    let mut gain: Vec<i64> = (0..n).map(|i| (0..n).map(|j| if s[i] == s[j] { w[i][j] } else { -w[i][j] }).sum()).collect();
    let mut tabu = vec![0usize; n];
    let mut value = objective(x, &s);
    let (mut best, mut best_s) = (value, s.clone());
    for it in 1..=iterations {
        let mut m = usize::MAX;
        for i in 0..n {
            if tabu[i] > it && value + gain[i] <= best {
                continue;
            }
            if m == usize::MAX || gain[i] > gain[m] || (gain[i] == gain[m] && rand::random::<bool>()) {
                m = i;
            }
        }
        if m == usize::MAX {
            continue;
        }
        value += gain[m];
        s[m] = 1 - s[m];
        tabu[m] = it + 8 + rnd(8);
        gain[m] = -gain[m];
        for j in 0..n {
            if j != m {
                gain[j] += if s[j] == s[m] { 2 } else { -2 } * w[m][j];
            }
        }
        if value > best {
            best = value;
            best_s = s.clone();
        }
    }
    best_s
}

/// Simulated annealing with segment moves, for tour (reversal) and ordering (insertion).
fn anneal(x: &Instance, iterations: usize) -> Vec<usize> {
    let (n, a) = (x.n, &x.a);
    let tour = x.kind == "tour";
    let mut p = shuffled(n);
    let (mut cost, mut best, mut best_p) = (0i64, 0i64, p.clone());
    let (t0, t1): (f64, f64) = if tour { (40.0, 1.0) } else { (150.0, 8.0) };
    for it in 0..iterations {
        let temp: f64 = t0 * (t1 / t0).powf(it as f64 / iterations as f64);
        let (mut i, mut j) = (rnd(n), rnd(n));
        if i == j {
            continue;
        }
        let d: i64;
        if tour {
            if i > j {
                std::mem::swap(&mut i, &mut j);
            }
            if i == 0 && j == n - 1 {
                continue;
            }
            let before = p[(i + n - 1) % n];
            let after = p[(j + 1) % n];
            d = a[before][p[j]] + a[p[i]][after] - a[before][p[i]] - a[p[j]][after];
        } else {
            let v = p[i];
            let dir: i64 = if i < j { 1 } else { -1 };
            let mut t = 0;
            let mut k = i as i64 + dir;
            while k != j as i64 + dir {
                let q = p[k as usize];
                t += dir * (a[v][q] - a[q][v]);
                k += dir;
            }
            d = t;
        }
        if d > 0 && rand::random::<f64>() >= (-(d as f64) / temp).exp() {
            continue;
        }
        if tour {
            p[i..=j].reverse();
        } else {
            let v = p[i];
            if i < j {
                for k in i..j {
                    p[k] = p[k + 1];
                }
            } else {
                for k in (j + 1..=i).rev() {
                    p[k] = p[k - 1];
                }
            }
            p[j] = v;
        }
        cost += d;
        if cost < best {
            best = cost;
            best_p = p.clone();
        }
    }
    best_p
}

/// Turn a final state into the procedure that reaches it from the fixed start.
pub fn derive(x: &Instance, target: &[usize]) -> Vec<Vec<i64>> {
    let perm = is_perm(&x.kind);
    let mut steps = vec![];
    let mut cur: Vec<usize> = (0..x.n).map(|i| if perm { i } else { 0 }).collect();
    for i in 0..x.n {
        if cur[i] == target[i] {
            continue;
        }
        if perm {
            let j = cur.iter().position(|&c| c == target[i]).unwrap();
            cur.swap(i, j);
            steps.push(vec![i as i64, j as i64, objective(x, &cur)]);
        } else {
            cur[i] = target[i];
            steps.push(vec![i as i64, objective(x, &cur)]);
        }
    }
    steps
}

pub fn solve(x: &Instance) -> Vec<Vec<i64>> {
    let it = budget(&x.kind);
    let target = match x.kind.as_str() {
        "wiring" => solve_wiring(x, it),
        "polarity" => solve_polarity(x, it),
        _ => anneal(x, it),
    };
    derive(x, &target)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Match {
    pub kind: String,
    pub n: usize,
    pub seed: String,
    pub nonce: String,
    pub house: Solution,
    pub salt: String,
    pub commit: String,
}

pub fn commitment(house: &Solution, salt: &str) -> String {
    sha(&format!("{}|{}|{salt}", house.result, house.proof))
}

fn hex32() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

/// The house answers first and commits to its answer before the agent sees the problem.
pub fn new_match(game_id: &str, kind: &str) -> Match {
    loop {
        let seed = hex32();
        let x = instance(kind, &seed);
        let nonce = hex::encode(rand::random::<[u8; 16]>());
        let salt = hex32();
        let steps = solve(&x);
        // A random start that's already the house's answer leaves no steps: draw again.
        let Some(result) = steps.last().and_then(|s| s.last().copied()) else { continue };
        let house = Solution { result, proof: prove(game_id, &nonce, result, &steps), steps };
        assert!(verify(&x, game_id, &nonce, &house).is_ok(), "house failed its own check");
        let commit = commitment(&house, &salt);
        return Match { kind: kind.to_string(), n: x.n, seed, nonce, house, salt, commit };
    }
}

/// Full, independent re-check of a claimed win.
pub fn judge(game_id: &str, m: &Match, sol: &Solution) -> Result<(), String> {
    let x = instance(&m.kind, &m.seed);
    if m.commit != commitment(&m.house, &m.salt) || verify(&x, game_id, &m.nonce, &m.house).is_err() {
        return Err("house record is corrupt".into());
    }
    verify(&x, game_id, &m.nonce, sol).map_err(|(r, step)| match step {
        Some(s) => format!("{r} (step {s})"),
        None => r,
    })?;
    if better(&m.kind, sol.result, m.house.result) { Ok(()) } else { Err("valid, but not better than the house".into()) }
}

/// What leaves the server: the house's answer only once the game is over.
pub fn public_view(m: &Match, over: bool) -> Value {
    let mut v = json!({
        "kind": m.kind, "n": m.n, "seed": m.seed, "goal": if minimizes(&m.kind) { "minimize" } else { "maximize" },
        "nonce": m.nonce, "house_commitment": m.commit,
    });
    if over {
        v["house"] = json!({ "result": m.house.result, "steps": m.house.steps, "proof": m.house.proof, "salt": m.salt });
    }
    v
}

/// The rules, as agents read them.
pub fn rules() -> Value {
    let ex_steps = vec![vec![0, 1, 7], vec![1, 2, 5]];
    json!({
        "how_to_win": "Submit a verified result strictly better than the house's. Ties lose. One submission per game, within 10 minutes. A wrong procedure, value or proof loses. The game is picked at random; it can't be requested or swapped.",
        "data": "Diagonals are zero. wiring, polarity and tour matrices are symmetric and defined for i<j; ordering is directed and defined for every i != j. entry = lo + (first 8 hex digits of sha256(\"<seed>|<name>|<i>|<j>\") as an integer, mod m). wiring: flow and distance use lo=0, m=10. polarity: weight uses lo=-9, m=19. tour: leg uses lo=1, m=100. ordering: pref uses lo=0, m=100.",
        "data_example": { "seed": "00", "name": "flow", "i": 0, "j": 1, "value": instance("wiring", "00").a[0][1] },
        "wiring": "Assign n parts to n slots. Start: slot[i] = i. Cost = sum over i<j of flow[i][j] * distance[slot[i]][slot[j]]. Minimize. Step [i, j, cost_after] with i<j swaps slot[i] and slot[j].",
        "polarity": "Give each of n nodes a side, 0 or 1. Start: all 0. Value = sum of weight[i][j] over i<j on different sides. Maximize. Step [i, value_after] flips node i.",
        "tour": "Visit n stops in a loop. Start: stop[i] = i. Length = sum over i of leg[stop[i]][stop[(i+1) mod n]]. Minimize. Step [i, j, length_after] with i<j swaps stop[i] and stop[j].",
        "ordering": "Rank n items. Start: item[i] = i. Value = sum over i<j of pref[item[i]][item[j]]. Maximize. Step [i, j, value_after] with i<j swaps item[i] and item[j].",
        "steps": format!("1 to {MAX_STEPS} steps, replayed in order from the start. Every value after a step must be exact. result is the last one."),
        "proof": "Lowercase hex SHA-256 of UTF-8 text. h0 = sha256(\"<game_id>|<nonce>\"). For step k from 1: hk = sha256(\"<h(k-1)>|<k>|<step values joined by commas>\"). proof = sha256(\"<last h>|<result>\").",
        "proof_example": { "game_id": "00000000-0000-4000-8000-000000000000", "nonce": "00", "steps": ex_steps, "result": 5, "proof": prove("00000000-0000-4000-8000-000000000000", "00", 5, &ex_steps) },
        "fairness": "house_commitment = sha256(\"<house result>|<house proof>|<salt>\"). The house's result, steps, proof and salt are revealed when the game ends, so you can check them by the same rules.",
    })
}
