//! Orvyn Arena: the rules of Orvyn's own games, shared by the browser and the server.
//!
//! - [`ace`]: Ace, the racing game. Deterministic physics at 60 Hz, one input byte per tick, so the
//!   server can replay a race to the exact result the player saw.
//! - [`kizuna`]: Kizuna, the card game. Played on the server only; players and bots send actions.
//! - [`cast`]: the characters both games share.
//!
//! The browser loads this crate as WebAssembly (see [`wasm`]) for Ace's physics and bots.

pub mod ace;
pub mod cast;
pub mod kizuna;
pub mod rng;
pub mod tcg;
#[cfg(target_arch = "wasm32")]
pub mod wasm;

/// Everything the client shows before a game: cars, tracks, the cast, cards and leaders.
pub fn catalog() -> serde_json::Value {
    serde_json::json!({
        "cars": ace::CARS,
        "tracks": ace::TRACKS.iter().map(|t| serde_json::json!({ "id": t.id, "name": t.name, "scene": t.scene, "blurb": t.blurb, "laps": t.laps })).collect::<Vec<_>>(),
        "cast": cast::CAST,
        "kizuna": kizuna::catalog(),
        "tcg": tcg::catalog(),
    })
}
