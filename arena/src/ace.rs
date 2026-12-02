//! Ace: arcade racing on closed circuits, simulated at a fixed 60 Hz.
//!
//! - A track is a closed Catmull-Rom spline through control points (metres, with height for the
//!   picture). Physics is on the ground plane: grip, drift, nitro, rumble strips, grass and walls.
//! - A car is driven by one byte per tick ([`Input`]). Cars don't collide with each other, so each
//!   car's race depends only on its own inputs: the server replays a player's input log to get the
//!   same finish time the player saw, and that's what results and stakes are settled on.
//! - Bots are input generators ([`Bot`]) on the same physics, seeded, so they drive the same way in
//!   the browser and on the server.
//!
//! All maths is f64 with libm for the transcendental functions: bit-identical in WebAssembly and
//! natively.

use serde::Serialize;

use crate::rng::Rng;

pub const HZ: u32 = 60;
pub const DT: f64 = 1.0 / HZ as f64;
/// Lights out after 3 seconds.
pub const COUNTDOWN: u32 = 3 * HZ;
/// Sectors a lap is split into; each must be passed in order.
pub const SECTORS: usize = 8;
/// A race can't run longer than this (ticks after the start).
pub const MAX_TICKS: u32 = 10 * 60 * HZ;
const PI: f64 = core::f64::consts::PI;

// ---------- Input ----------

/// One tick of driving, packed in a byte: bits 0-1 pedal (0 coast, 1 throttle, 2 brake/reverse,
/// 3 reset: put the car back on the track, see [`Car::step`]),
/// bits 2-5 steering (0..=14, 7 is straight, 0 full left, 14 full right), bit 6 nitro, bit 7 drift.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Input {
    pub pedal: u8,
    pub steer: f64,
    pub nitro: bool,
    pub drift: bool,
    /// Back on the track (pedal 3). Old races never sent it, so they replay unchanged.
    pub reset: bool,
}

impl Input {
    pub fn decode(b: u8) -> Input {
        let pedal = b & 3;
        let s = ((b >> 2) & 15).min(14) as f64;
        Input { pedal: if pedal == 3 { 0 } else { pedal }, steer: (s - 7.0) / 7.0, nitro: b & 64 != 0, drift: b & 128 != 0, reset: pedal == 3 }
    }

    pub fn encode(&self) -> u8 {
        let s = (libm::round(self.steer.clamp(-1.0, 1.0) * 7.0) + 7.0) as u8;
        (if self.reset { 3 } else { self.pedal & 3 }) | (s << 2) | if self.nitro { 64 } else { 0 } | if self.drift { 128 } else { 0 }
    }
}

/// The byte for "no input": coasting, wheel straight.
pub const IDLE: u8 = 7 << 2;

// ---------- Cars ----------

#[derive(Debug, Clone, Copy, Serialize)]
pub struct CarSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub maker: &'static str,
    /// What the 3D body is built from.
    pub body: &'static str,
    pub class: &'static str,
    pub blurb: &'static str,
    /// m/s
    pub top: f64,
    /// m/s² at a standstill
    pub accel: f64,
    pub brake: f64,
    /// rad/s of yaw at full lock around 30 m/s
    pub turn: f64,
    /// share of sideways speed the tyres take out per tick
    pub grip: f64,
    /// top speed and pull multiplier while the nitro burns
    pub nitro: f64,
    /// how fast drifting fills the nitro meter
    pub charge: f64,
}

/// The garage: original luxury cars, each with its own character.
pub const CARS: &[CarSpec] = &[
    CarSpec { id: "aurelia-gt", name: "Aurelia GT", maker: "Aurelia", body: "gt", class: "Grand tourer", blurb: "A long-legged V12 tourer: stable, quick everywhere, forgiving at the limit.", top: 84.0, accel: 16.0, brake: 34.0, turn: 2.15, grip: 0.20, nitro: 1.18, charge: 1.0 },
    CarSpec { id: "vanta-r", name: "Vanta R", maker: "Vanta", body: "hyper", class: "Hypercar", blurb: "The fastest thing in the garage in a straight line. Brakes late, turns reluctantly.", top: 92.0, accel: 18.5, brake: 36.0, turn: 1.95, grip: 0.16, nitro: 1.20, charge: 0.9 },
    CarSpec { id: "solenne-spyder", name: "Solenne Spyder", maker: "Solenne", body: "roadster", class: "Roadster", blurb: "Light, open and eager to rotate. Wins on twisty tracks.", top: 80.0, accel: 17.5, brake: 37.0, turn: 2.55, grip: 0.21, nitro: 1.16, charge: 1.1 },
    CarSpec { id: "kestrel-s", name: "Kestrel S", maker: "Kestrel", body: "wedge", class: "Supercar", blurb: "A mid-engined wedge with sharp turn-in and a short fuse.", top: 88.0, accel: 17.0, brake: 35.0, turn: 2.30, grip: 0.18, nitro: 1.18, charge: 1.0 },
    CarSpec { id: "mirage-lm", name: "Mirage LM", maker: "Mirage", body: "proto", class: "Endurance prototype", blurb: "Built for long fast corners: huge grip, a little lazy off the line.", top: 89.0, accel: 15.0, brake: 38.0, turn: 2.20, grip: 0.23, nitro: 1.15, charge: 0.85 },
    CarSpec { id: "ronin-gtx", name: "Ronin GT-X", maker: "Ronin", body: "coupe", class: "Tuner coupe", blurb: "Turbo coupe that loves to slide. Drift to keep the nitro topped up.", top: 83.0, accel: 16.5, brake: 33.0, turn: 2.45, grip: 0.15, nitro: 1.22, charge: 1.45 },
    CarSpec { id: "halcyon-e", name: "Halcyon E", maker: "Halcyon", body: "electric", class: "Electric hyper", blurb: "Instant torque and a flat top end. Nobody leaves a hairpin faster.", top: 85.0, accel: 20.5, brake: 34.0, turn: 2.20, grip: 0.19, nitro: 1.14, charge: 0.95 },
    CarSpec { id: "saber-v12", name: "Saber V12", maker: "Saber", body: "muscle", class: "Front-engined coupe", blurb: "Long bonnet, big heart. Carries speed, wants room to breathe.", top: 87.0, accel: 16.0, brake: 32.0, turn: 2.05, grip: 0.17, nitro: 1.21, charge: 1.15 },
];

pub fn car(id: &str) -> Option<&'static CarSpec> {
    CARS.iter().find(|c| c.id == id)
}

// ---------- Tracks ----------

#[derive(Debug, Clone, Copy, Serialize)]
pub struct TrackDef {
    pub id: &'static str,
    pub name: &'static str,
    /// The backdrop the picture uses.
    pub scene: &'static str,
    pub blurb: &'static str,
    pub laps: u8,
    /// tarmac width, metres
    pub width: f64,
    /// (x, z, height)
    #[serde(skip)]
    pub points: &'static [(f64, f64, f64)],
}

pub const TRACKS: &[TrackDef] = &[
    TrackDef {
        id: "neon-harbor",
        name: "Neon Harbor",
        scene: "harbor-night",
        blurb: "Docks and towers after midnight. Two long straights and a chicane by the water.",
        laps: 3,
        width: 16.0,
        points: &[(0.0, 0.0, 0.0), (300.0, 0.0, 0.0), (420.0, 40.0, 0.0), (470.0, 150.0, 0.0), (430.0, 260.0, 1.0), (330.0, 300.0, 2.0), (250.0, 360.0, 2.0), (240.0, 470.0, 1.0), (150.0, 540.0, 0.0), (0.0, 540.0, 0.0), (-120.0, 480.0, 0.0), (-160.0, 360.0, 0.0), (-100.0, 250.0, 0.0), (-160.0, 140.0, 0.0), (-120.0, 40.0, 0.0)],
    },
    TrackDef {
        id: "sakura-pass",
        name: "Sakura Pass",
        scene: "mountain-sakura",
        blurb: "A mountain road through cherry blossom: climbs, hairpins and a fast run down.",
        laps: 3,
        width: 14.0,
        points: &[(0.0, 0.0, 0.0), (200.0, -20.0, 4.0), (380.0, 40.0, 10.0), (470.0, 180.0, 18.0), (400.0, 300.0, 22.0), (260.0, 290.0, 18.0), (180.0, 380.0, 12.0), (260.0, 500.0, 8.0), (140.0, 600.0, 4.0), (-60.0, 560.0, 2.0), (-160.0, 430.0, 6.0), (-90.0, 300.0, 12.0), (-220.0, 200.0, 10.0), (-200.0, 60.0, 4.0)],
    },
    TrackDef {
        id: "azure-coast",
        name: "Azure Coast",
        scene: "coast-day",
        blurb: "Sweepers along the sea cliffs in full sun. Flat out, if you dare.",
        laps: 3,
        width: 16.0,
        points: &[(0.0, 0.0, 0.0), (400.0, 0.0, 0.0), (650.0, 80.0, 2.0), (760.0, 260.0, 4.0), (700.0, 450.0, 6.0), (500.0, 520.0, 4.0), (300.0, 480.0, 2.0), (150.0, 560.0, 2.0), (-50.0, 520.0, 1.0), (-150.0, 360.0, 0.0), (-100.0, 180.0, 0.0)],
    },
    TrackDef {
        id: "skyline-loop",
        name: "Skyline Loop",
        scene: "skyline-dusk",
        blurb: "An elevated ring road above the city at dusk. Tight, technical, unforgiving walls.",
        laps: 4,
        width: 13.0,
        points: &[(0.0, 0.0, 8.0), (220.0, 0.0, 8.0), (320.0, 80.0, 12.0), (300.0, 200.0, 16.0), (180.0, 240.0, 16.0), (120.0, 340.0, 12.0), (200.0, 440.0, 8.0), (80.0, 520.0, 6.0), (-80.0, 480.0, 6.0), (-140.0, 340.0, 8.0), (-60.0, 220.0, 10.0), (-140.0, 100.0, 10.0), (-100.0, 20.0, 8.0)],
    },
];

pub fn track_def(id: &str) -> Option<&'static TrackDef> {
    TRACKS.iter().find(|t| t.id == id)
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Sample {
    pub x: f64,
    pub z: f64,
    pub y: f64,
    /// unit tangent
    pub tx: f64,
    pub tz: f64,
    /// distance from the start line
    pub s: f64,
    /// signed curvature (1/m), positive turning left
    pub k: f64,
}

#[derive(Debug, Clone)]
pub struct Track {
    pub def: &'static TrackDef,
    pub samples: Vec<Sample>,
    pub length: f64,
}

const STEPS: usize = 24;

fn catmull(p0: f64, p1: f64, p2: f64, p3: f64, t: f64) -> f64 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1) + (-p0 + p2) * t + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2 + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

impl Track {
    pub fn new(def: &'static TrackDef) -> Track {
        let p = def.points;
        let n = p.len();
        let mut pts: Vec<(f64, f64, f64)> = Vec::with_capacity(n * STEPS);
        for i in 0..n {
            let (a, b, c, d) = (p[(i + n - 1) % n], p[i], p[(i + 1) % n], p[(i + 2) % n]);
            for j in 0..STEPS {
                let t = j as f64 / STEPS as f64;
                pts.push((catmull(a.0, b.0, c.0, d.0, t), catmull(a.1, b.1, c.1, d.1, t), catmull(a.2, b.2, c.2, d.2, t)));
            }
        }
        let m = pts.len();
        let mut samples = Vec::with_capacity(m);
        let mut s = 0.0;
        for i in 0..m {
            let (x, z, y) = pts[i];
            let (nx, nz, _) = pts[(i + 1) % m];
            let (dx, dz) = (nx - x, nz - z);
            let len = libm::sqrt(dx * dx + dz * dz).max(1e-9);
            samples.push(Sample { x, z, y, tx: dx / len, tz: dz / len, s, k: 0.0 });
            s += len;
        }
        for i in 0..m {
            let a = samples[(i + m - 1) % m];
            let b = samples[i];
            let cross = a.tx * b.tz - a.tz * b.tx;
            let dot = a.tx * b.tx + a.tz * b.tz;
            let ds = (b.s - a.s).rem_euclid(s).max(1e-6);
            samples[i].k = libm::atan2(cross, dot) / ds;
        }
        Track { def, samples, length: s }
    }

    pub fn by_id(id: &str) -> Option<Track> {
        track_def(id).map(Track::new)
    }

    /// The point on the centre line `s` metres from the start (wrapping), and its sample index.
    pub fn at(&self, s: f64) -> (usize, f64, f64, f64, f64, f64) {
        let s = s.rem_euclid(self.length);
        // samples are in order of s: binary search
        let i = match self.samples.binary_search_by(|p| p.s.partial_cmp(&s).unwrap_or(core::cmp::Ordering::Less)) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let a = self.samples[i];
        let b = self.samples[(i + 1) % self.samples.len()];
        let seg = (b.s - a.s).rem_euclid(self.length).max(1e-9);
        let t = ((s - a.s) / seg).clamp(0.0, 1.0);
        (i, a.x + (b.x - a.x) * t, a.z + (b.z - a.z) * t, a.y + (b.y - a.y) * t, a.tx, a.tz)
    }

    /// Nearest point on the centre line, searching around `hint`: (index, s, signed lateral offset
    /// (positive to the left), height).
    pub fn locate(&self, x: f64, z: f64, hint: usize) -> (usize, f64, f64, f64) {
        let m = self.samples.len();
        let search = |from: isize, to: isize| {
            let mut best = (f64::MAX, 0usize, 0.0f64);
            for o in from..=to {
                let i = (hint as isize + o).rem_euclid(m as isize) as usize;
                let a = self.samples[i];
                let b = self.samples[(i + 1) % m];
                let (sx, sz) = (b.x - a.x, b.z - a.z);
                let l2 = (sx * sx + sz * sz).max(1e-12);
                let t = (((x - a.x) * sx + (z - a.z) * sz) / l2).clamp(0.0, 1.0);
                let (px, pz) = (a.x + sx * t, a.z + sz * t);
                let d = (x - px) * (x - px) + (z - pz) * (z - pz);
                if d < best.0 {
                    best = (d, i, t);
                }
            }
            best
        };
        let mut best = search(-12, 30);
        if best.0 > (self.def.width * 4.0) * (self.def.width * 4.0) {
            best = search(0, m as isize - 1);
        }
        let (_, i, t) = best;
        let a = self.samples[i];
        let b = self.samples[(i + 1) % m];
        let seg = (b.s - a.s).rem_euclid(self.length);
        let (px, pz) = (a.x + (b.x - a.x) * t, a.z + (b.z - a.z) * t);
        // left normal of the tangent (tx, tz) is (-tz, tx)
        let lat = (x - px) * -a.tz + (z - pz) * a.tx;
        (i, (a.s + seg * t).rem_euclid(self.length), lat, a.y + (b.y - a.y) * t)
    }
}

// ---------- One car ----------

#[derive(Debug, Clone, Serialize)]
pub struct Car {
    #[serde(skip)]
    pub spec: &'static CarSpec,
    pub x: f64,
    pub z: f64,
    pub y: f64,
    pub heading: f64,
    pub vx: f64,
    pub vz: f64,
    /// signed forward speed and sideways slip, m/s
    pub speed: f64,
    pub slip: f64,
    pub steer: f64,
    pub nitro: f64,
    pub boosting: bool,
    pub drifting: bool,
    pub offroad: bool,
    /// laps started (the first crossing of the line starts lap 1)
    pub lap: u32,
    pub sector: usize,
    /// along the centre line, 0..length
    pub s: f64,
    pub lateral: f64,
    pub hint: usize,
    /// ticks after the start when it crossed the line for the last time
    pub finished: Option<u32>,
    pub wall_hits: u32,
    pub best_lap: Option<u32>,
    pub lap_started: u32,
    /// the tick of its last reset (0: never)
    pub last_reset: u32,
}

/// The least time between two resets: 3 seconds.
pub const RESET_COOLDOWN: u32 = 3 * HZ;
/// A car may only be reset when it's off the road or nearly stopped (m/s).
pub const RESET_BELOW: f64 = 4.0;

impl Car {
    /// A car on the grid, `slot` places behind the line (two columns).
    pub fn on_grid(track: &Track, spec: &'static CarSpec, slot: usize) -> Car {
        let back = 12.0 + (slot / 2) as f64 * 9.0 + if slot % 2 == 1 { 4.5 } else { 0.0 };
        let (i, cx, cz, cy, tx, tz) = track.at(track.length - back);
        let side = if slot % 2 == 0 { 1.0 } else { -1.0 } * track.def.width * 0.22;
        let (x, z) = (cx - tz * side, cz + tx * side);
        Car {
            spec,
            x,
            z,
            y: cy,
            heading: libm::atan2(tz, tx),
            vx: 0.0,
            vz: 0.0,
            speed: 0.0,
            slip: 0.0,
            steer: 0.0,
            nitro: 0.15,
            boosting: false,
            drifting: false,
            offroad: false,
            lap: 0,
            sector: SECTORS - 1,
            s: track.length - back,
            lateral: side,
            hint: i,
            finished: None,
            wall_hits: 0,
            best_lap: None,
            lap_started: 0,
            last_reset: 0,
        }
    }

    /// Progress through the race in metres (negative on the grid); ranks cars that haven't finished.
    pub fn progress(&self, track: &Track) -> f64 {
        if self.lap == 0 { self.s - track.length } else { (self.lap - 1) as f64 * track.length + self.s }
    }

    /// One tick. `tick` counts from the first tick of the countdown.
    pub fn step(&mut self, track: &Track, input: Input, tick: u32) {
        if self.finished.is_some() {
            // after the flag: roll to a stop on the racing line
            self.speed *= 0.985;
            self.integrate(track, Input { pedal: 0, steer: 0.0, nitro: false, drift: false, reset: false }, false);
            return;
        }
        if tick < COUNTDOWN {
            return;
        }
        // Reset: a car that's off the road or stuck goes back to the centre line where it is along
        // the lap, facing the way the track runs, at a standstill. Not more than once every 3 s, so
        // it can't be used to skip ahead, and losing all its speed is the price.
        if input.reset && (self.offroad || self.speed.abs() < RESET_BELOW) && (self.last_reset == 0 || tick - self.last_reset >= RESET_COOLDOWN) {
            let (i, cx, cz, cy, tx, tz) = track.at(self.s);
            self.x = cx;
            self.z = cz;
            self.y = cy;
            self.heading = libm::atan2(tz, tx);
            self.vx = 0.0;
            self.vz = 0.0;
            self.speed = 0.0;
            self.slip = 0.0;
            self.steer = 0.0;
            self.lateral = 0.0;
            self.offroad = false;
            self.hint = i;
            self.last_reset = tick;
            return;
        }
        self.integrate(track, input, true);
        let race_tick = tick - COUNTDOWN;
        // sectors and laps
        let sector = ((self.s / track.length) * SECTORS as f64) as usize % SECTORS;
        if sector == (self.sector + 1) % SECTORS {
            if sector == 0 {
                if self.lap > 0 {
                    let t = race_tick - self.lap_started;
                    self.best_lap = Some(self.best_lap.map_or(t, |b| b.min(t)));
                }
                self.lap += 1;
                self.lap_started = race_tick;
                if self.lap > track.def.laps as u32 {
                    self.finished = Some(race_tick);
                }
            }
            self.sector = sector;
        }
    }

    fn integrate(&mut self, track: &Track, input: Input, live: bool) {
        let spec = self.spec;
        let (fx, fz) = (libm::cos(self.heading), libm::sin(self.heading));
        let (rx, rz) = (-fz, fx);
        let mut vf = self.vx * fx + self.vz * fz;
        let mut vl = self.vx * rx + self.vz * rz;

        let boosting = live && input.nitro && self.nitro > 0.0 && input.pedal == 1;
        self.boosting = boosting;
        if boosting {
            self.nitro = (self.nitro - 0.0085).max(0.0);
        }
        let top = spec.top * if self.offroad { 0.55 } else { 1.0 } * if boosting { spec.nitro } else { 1.0 };
        let accel = spec.accel * if boosting { 1.0 + (spec.nitro - 1.0) * 4.0 } else { 1.0 };
        let a = match input.pedal {
            1 => {
                let r = (vf / top).clamp(-1.0, 1.5);
                accel * (1.0 - r * r)
            }
            2 if vf > 0.5 => -spec.brake,
            2 => -accel * 0.45 * (1.0 + vf / 14.0).max(0.0),
            _ => -(0.8 + 0.00045 * vf * vf) * vf.signum(),
        };
        vf += a * DT;
        if vf > top {
            vf -= (vf - top) * 0.05;
        }
        if input.pedal != 1 && vf.abs() < 0.2 {
            vf = 0.0;
        }

        // steering: the wheel moves towards the input, and yaw falls away at high speed
        let target = input.steer;
        self.steer += (target - self.steer).clamp(-0.12, 0.12);
        let pace = (vf.abs() / 10.0).min(1.0) * (1.0 - 0.42 * (vf.abs() / spec.top).min(1.0));
        let drift = live && input.drift && vf > 12.0;
        self.drifting = drift && vl.abs() > 2.5;
        let yaw = self.steer * spec.turn * pace * vf.signum() * if drift { 1.45 } else { 1.0 };
        // positive steer turns right as the driver sees it (heading grows clockwise from above)
        self.heading += yaw * DT;
        if self.heading > PI {
            self.heading -= 2.0 * PI;
        } else if self.heading < -PI {
            self.heading += 2.0 * PI;
        }

        // grip takes out sideways speed; drifting and grass let it slide
        let grip = if drift { spec.grip * 0.22 } else if self.offroad { spec.grip * 0.6 } else { spec.grip };
        vl -= vl * grip;
        if live && vl.abs() > 2.5 && vf > 10.0 {
            self.nitro = (self.nitro + vl.abs() * 0.00045 * spec.charge * if drift { 1.6 } else { 0.5 }).min(1.0);
        }
        // a slide costs a little speed
        vf -= vl.abs() * 0.004;

        let (fx, fz) = (libm::cos(self.heading), libm::sin(self.heading));
        let (rx, rz) = (-fz, fx);
        self.vx = fx * vf + rx * vl;
        self.vz = fz * vf + rz * vl;
        self.x += self.vx * DT;
        self.z += self.vz * DT;

        // where we are on the track
        let (i, s, lat, y) = track.locate(self.x, self.z, self.hint);
        self.hint = i;
        self.s = s;
        self.y = y;
        let half = track.def.width / 2.0;
        self.offroad = lat.abs() > half + 1.2;
        let wall = half + 5.0;
        if lat.abs() > wall {
            let smp = track.samples[i];
            let (nx, nz) = (-smp.tz, smp.tx);
            let over = lat.abs() - wall;
            let sign = lat.signum();
            self.x -= nx * over * sign;
            self.z -= nz * over * sign;
            // bounce off the wall: lose the speed into it, scrape the rest
            let into = (self.vx * nx + self.vz * nz) * sign;
            if into > 0.0 {
                self.vx -= nx * sign * into * 1.35;
                self.vz -= nz * sign * into * 1.35;
            }
            self.vx *= 0.93;
            self.vz *= 0.93;
            self.wall_hits += 1;
            let (_, s2, lat2, _) = track.locate(self.x, self.z, self.hint);
            self.s = s2;
            self.lateral = lat2;
        } else {
            self.lateral = lat;
        }
        let (fx, fz) = (libm::cos(self.heading), libm::sin(self.heading));
        self.speed = self.vx * fx + self.vz * fz;
        self.slip = self.vx * -fz + self.vz * fx;
    }
}

// ---------- Bots ----------

#[derive(Debug, Clone, Serialize)]
pub struct Bot {
    /// 0 (gentle) to 1 (fast)
    pub skill: f64,
    #[serde(skip)]
    rng: Rng,
    wobble: f64,
}

impl Bot {
    pub fn new(skill: f64, seed: u64) -> Bot {
        Bot { skill: skill.clamp(0.0, 1.0), rng: Rng::new(seed), wobble: 0.0 }
    }

    /// The bot's input for this tick.
    pub fn drive(&mut self, track: &Track, car: &Car, tick: u32) -> u8 {
        if tick < COUNTDOWN {
            return Input { pedal: 1, ..Default::default() }.encode();
        }
        let v = car.speed.max(0.0);
        // aim at a point ahead on a line that cuts the inside of corners
        let look = 10.0 + v * 0.5;
        let (_, ax, az, _, atx, atz) = track.at(car.s + look);
        let k_ahead = self.curvature(track, car.s + look * 0.6, 40.0);
        let half = track.def.width / 2.0;
        let line = (-k_ahead * 900.0).clamp(-1.0, 1.0) * half * (0.25 + 0.4 * self.skill);
        let (tx, tz) = (ax - atz * line, az + atx * line);
        let want = libm::atan2(tz - car.z, tx - car.x);
        let mut diff = want - car.heading;
        while diff > PI {
            diff -= 2.0 * PI;
        }
        while diff < -PI {
            diff += 2.0 * PI;
        }
        // small human wobble, less for better bots
        if self.rng.unit() < 0.05 {
            self.wobble = (self.rng.unit() - 0.5) * 0.35 * (1.0 - self.skill);
        }
        let steer = (diff * 3.2 - self.wobble).clamp(-1.0, 1.0);

        // brake for the tightest bend in braking range
        let range = 25.0 + v * 1.6;
        let k = self.max_curvature(track, car.s + 5.0, range).max(1e-4);
        let lat_g = 16.0 + 14.0 * self.skill + car.spec.grip * 40.0;
        let safe = libm::sqrt(lat_g / k);
        let pedal = if v > safe * 1.06 && v > 20.0 { 2 } else { 1 };
        let straight = self.max_curvature(track, car.s, 120.0) < 0.004;
        let nitro = straight && car.nitro > 0.3 - 0.2 * self.skill && pedal == 1;
        let drift = !straight && k > 0.018 && v > 28.0 && self.skill > 0.4;
        Input { pedal, steer, nitro, drift, reset: false }.encode()
    }

    fn curvature(&self, track: &Track, from: f64, span: f64) -> f64 {
        let mut sum = 0.0;
        let n = 6;
        for j in 0..n {
            let (i, ..) = track.at(from + span * j as f64 / n as f64);
            sum += track.samples[i].k;
        }
        sum / n as f64
    }

    fn max_curvature(&self, track: &Track, from: f64, span: f64) -> f64 {
        let mut m: f64 = 0.0;
        let steps = (span / 6.0).ceil() as usize;
        for j in 0..=steps {
            let (i, ..) = track.at(from + j as f64 * 6.0);
            m = m.max(track.samples[i].k.abs());
        }
        m
    }
}

// ---------- Verification ----------

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Run {
    /// ticks after the lights went out, if it finished
    pub finished: Option<u32>,
    pub best_lap: Option<u32>,
    pub progress: f64,
    pub laps: u32,
    pub wall_hits: u32,
}

/// Replay one car's inputs (one byte per tick, from the first countdown tick): what the server
/// trusts.
pub fn replay(track: &Track, spec: &'static CarSpec, slot: usize, inputs: &[u8]) -> Run {
    let mut car = Car::on_grid(track, spec, slot);
    let cap = (COUNTDOWN + MAX_TICKS) as usize;
    for (t, b) in inputs.iter().take(cap).enumerate() {
        car.step(track, Input::decode(*b), t as u32);
        if car.finished.is_some() {
            break;
        }
    }
    Run { finished: car.finished, best_lap: car.best_lap, progress: car.progress(track), laps: car.lap, wall_hits: car.wall_hits }
}

/// A bot's whole race, as the server runs it.
pub fn bot_run(track: &Track, spec: &'static CarSpec, slot: usize, skill: f64, seed: u64, ticks: u32) -> (Run, Vec<u8>) {
    let mut car = Car::on_grid(track, spec, slot);
    let mut bot = Bot::new(skill, seed);
    let mut log = Vec::new();
    for t in 0..ticks.min(COUNTDOWN + MAX_TICKS) {
        let b = bot.drive(track, &car, t);
        log.push(b);
        car.step(track, Input::decode(b), t);
        if car.finished.is_some() {
            break;
        }
    }
    (Run { finished: car.finished, best_lap: car.best_lap, progress: car.progress(track), laps: car.lap, wall_hits: car.wall_hits }, log)
}

/// A snapshot of a car for drawing: [x, y, z, heading, speed, slip, steer, nitro, boosting,
/// drifting, lap, progress].
pub fn snapshot(track: &Track, car: &Car) -> [f64; 12] {
    [car.x, car.y, car.z, car.heading, car.speed, car.slip, car.steer, car.nitro, car.boosting as u8 as f64, car.drifting as u8 as f64, car.lap as f64, car.progress(track)]
}

/// Placings: finished cars by time, then the rest by distance covered.
pub fn placings(runs: &[Run]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..runs.len()).collect();
    idx.sort_by(|&a, &b| match (runs[a].finished, runs[b].finished) {
        (Some(x), Some(y)) => x.cmp(&y).then(a.cmp(&b)),
        (Some(_), None) => core::cmp::Ordering::Less,
        (None, Some(_)) => core::cmp::Ordering::Greater,
        (None, None) => runs[b].progress.partial_cmp(&runs[a].progress).unwrap_or(core::cmp::Ordering::Equal).then(a.cmp(&b)),
    });
    idx
}

/// The winner, if there is one: somebody finished, and nobody finished on the same tick. A grid slot
/// or a tie never decides a race (staked ones are refunded).
pub fn winner(runs: &[Run]) -> Option<usize> {
    let first = runs.iter().filter_map(|r| r.finished).min()?;
    let mut at = runs.iter().enumerate().filter(|(_, r)| r.finished == Some(first));
    let w = at.next()?.0;
    at.next().is_none().then_some(w)
}

/// A whole track for drawing: the centre line every few metres, with width and scene.
pub fn track_view(track: &Track) -> serde_json::Value {
    let step = 4.0;
    let n = (track.length / step) as usize;
    let mut line = Vec::with_capacity(n * 3);
    for j in 0..n {
        let (_, x, z, y, ..) = track.at(j as f64 * step);
        line.push((x * 10.0).round() / 10.0);
        line.push((y * 10.0).round() / 10.0);
        line.push((z * 10.0).round() / 10.0);
    }
    serde_json::json!({ "id": track.def.id, "name": track.def.name, "scene": track.def.scene, "blurb": track.def.blurb, "laps": track.def.laps, "width": track.def.width, "length": track.length, "sectors": SECTORS, "line": line })
}
