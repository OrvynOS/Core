//! The WebAssembly boundary for Ace: plain exported functions over linear memory, no bindings.
//!
//! 1. `arena_alloc(len)` → write UTF-8 JSON → `ace_new(ptr, len)` with
//!    `{ track, cars: [{ car, slot, bot?: { skill, seed } }] }`. The track (for drawing) comes back
//!    as JSON at `arena_out_ptr()` / `arena_out_len()`.
//! 2. Each tick: write one input byte per human car (in car order) and call `ace_step(ptr, n)`.
//!    Bots drive themselves. `ace_frame()` points at `cars × FRAME` f64s: the snapshot of each car
//!    plus its finish tick and best lap (-1 when none).
//! 3. `ace_resim(car, ptr, len)`: drive a car again from the grid with these inputs (when the server
//!    corrected a few of them), up to the current tick.
//!
//! `arena_catalog()` puts the catalog JSON in the out buffer.

use std::cell::RefCell;

use crate::ace::{self, Bot, Car, Input, Track};

pub const FRAME: usize = 14;

struct Race {
    track: Track,
    cars: Vec<Car>,
    bots: Vec<Option<Bot>>,
    slots: Vec<usize>,
    tick: u32,
    frame: Vec<f64>,
}

thread_local! {
    static RACE: RefCell<Option<Race>> = const { RefCell::new(None) };
    static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn set_out(bytes: Vec<u8>) {
    OUT.with(|o| *o.borrow_mut() = bytes);
}

unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(ptr, len) } }
}

#[unsafe(no_mangle)]
pub extern "C" fn arena_alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len.max(1));
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn arena_free(ptr: *mut u8, len: usize) {
    drop(unsafe { Vec::from_raw_parts(ptr, 0, len.max(1)) });
}

#[unsafe(no_mangle)]
pub extern "C" fn arena_out_ptr() -> *const u8 {
    OUT.with(|o| o.borrow().as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn arena_out_len() -> usize {
    OUT.with(|o| o.borrow().len())
}

#[unsafe(no_mangle)]
pub extern "C" fn arena_catalog() {
    set_out(serde_json::to_vec(&crate::catalog()).unwrap_or_default());
}

fn fill(r: &mut Race) {
    r.frame.clear();
    for c in &r.cars {
        r.frame.extend_from_slice(&ace::snapshot(&r.track, c));
        r.frame.push(c.finished.map_or(-1.0, |t| t as f64));
        r.frame.push(c.best_lap.map_or(-1.0, |t| t as f64));
    }
}

/// 0 = ok, 1 = bad setup (the reason is in the out buffer).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ace_new(ptr: *const u8, len: usize) -> i32 {
    let setup: serde_json::Value = match serde_json::from_slice(unsafe { bytes(ptr, len) }) {
        Ok(v) => v,
        Err(e) => {
            set_out(format!("{{\"error\":\"{e}\"}}").into_bytes());
            return 1;
        }
    };
    let Some(track) = Track::by_id(setup["track"].as_str().unwrap_or("")) else {
        set_out(b"{\"error\":\"unknown track\"}".to_vec());
        return 1;
    };
    let mut cars = vec![];
    let mut bots = vec![];
    let mut slots = vec![];
    for c in setup["cars"].as_array().cloned().unwrap_or_default() {
        let Some(spec) = ace::car(c["car"].as_str().unwrap_or("")) else {
            set_out(b"{\"error\":\"unknown car\"}".to_vec());
            return 1;
        };
        let slot = c["slot"].as_u64().unwrap_or(0) as usize;
        slots.push(slot);
        cars.push(Car::on_grid(&track, spec, slot));
        bots.push(c.get("bot").filter(|b| b.is_object()).map(|b| Bot::new(b["skill"].as_f64().unwrap_or(0.5), b["seed"].as_u64().unwrap_or(1))));
    }
    set_out(serde_json::to_vec(&ace::track_view(&track)).unwrap_or_default());
    let mut r = Race { track, cars, bots, slots, tick: 0, frame: vec![] };
    fill(&mut r);
    RACE.with(|g| *g.borrow_mut() = Some(r));
    0
}

/// One tick: one input byte for each human car, in car order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ace_step(ptr: *const u8, n: usize) -> u32 {
    let inputs = unsafe { bytes(ptr, n) };
    RACE.with(|g| {
        let mut g = g.borrow_mut();
        let Some(r) = g.as_mut() else { return 0 };
        let mut h = 0;
        for i in 0..r.cars.len() {
            let b = match r.bots[i].as_mut() {
                Some(bot) => bot.drive(&r.track, &r.cars[i], r.tick),
                None => {
                    let b = inputs.get(h).copied().unwrap_or(ace::IDLE);
                    h += 1;
                    b
                }
            };
            let tick = r.tick;
            let track = &r.track;
            r.cars[i].step(track, Input::decode(b), tick);
        }
        r.tick += 1;
        fill(r);
        r.tick
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ace_resim(car: usize, ptr: *const u8, len: usize) {
    let inputs = unsafe { bytes(ptr, len) };
    RACE.with(|g| {
        let mut g = g.borrow_mut();
        let Some(r) = g.as_mut() else { return };
        let Some(c) = r.cars.get(car) else { return };
        let mut fresh = Car::on_grid(&r.track, c.spec, r.slots[car]);
        for t in 0..r.tick {
            fresh.step(&r.track, Input::decode(inputs.get(t as usize).copied().unwrap_or(ace::IDLE)), t);
        }
        r.cars[car] = fresh;
        fill(r);
    });
}


#[unsafe(no_mangle)]
pub extern "C" fn ace_frame() -> *const f64 {
    RACE.with(|g| g.borrow().as_ref().map_or(std::ptr::null(), |r| r.frame.as_ptr()))
}

#[unsafe(no_mangle)]
pub extern "C" fn ace_tick() -> u32 {
    RACE.with(|g| g.borrow().as_ref().map_or(0, |r| r.tick))
}
