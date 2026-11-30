//! The cast: eight original characters who race in Ace and lead decks in Kizuna. Their art and
//! voices are generated once (see `scripts/arena-art.mjs`); the descriptions here are what the
//! generator is told, so the art, the voice and the game stay the same person.

use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Character {
    pub id: &'static str,
    pub name: &'static str,
    /// Kizuna house
    pub house: &'static str,
    pub title: &'static str,
    pub bio: &'static str,
    /// What the art generator draws.
    pub look: &'static str,
    /// How the voice sounds (for the voice generator).
    pub voice: &'static str,
    /// The car they race in Ace by default.
    pub car: &'static str,
    /// Lines they say, by moment.
    #[serde(serialize_with = "lines")]
    pub lines: &'static [(&'static str, &'static str)],
}

fn lines<S: serde::Serializer>(v: &&'static [(&'static str, &'static str)], s: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut m = s.serialize_map(Some(v.len()))?;
    for (k, t) in v.iter() {
        m.serialize_entry(k, t)?;
    }
    m.end()
}

pub const CAST: &[Character] = &[
    Character {
        id: "akane",
        name: "Akane Hoshino",
        house: "ember",
        title: "The Crimson Comet",
        bio: "A former street racer who never learned to lift. Loud, warm, and impossible to shake off your bumper.",
        look: "young woman, 20s, short spiky crimson hair with one gold streak, amber eyes, confident grin, black racing jacket with red panels, fingerless gloves",
        voice: "bright, energetic young woman, playful and fearless",
        car: "kestrel-s",
        lines: &[("select", "Let's light it up!"), ("start", "Don't blink, you'll miss me."), ("overtake", "Too slow!"), ("win", "That's how a comet burns!"), ("lose", "Next time I'm not holding back."), ("burst", "Crimson Overdrive!")],
    },
    Character {
        id: "ryuji",
        name: "Ryuji Kaen",
        house: "ember",
        title: "Dragon of the Night Circuit",
        bio: "A quiet champion with a scar across his brow and a temper he keeps on a short chain. Respects only the fast.",
        look: "young man, mid 20s, long black hair tied back, red eyes, thin scar over left eyebrow, dark crimson long coat over racing suit, serious expression",
        voice: "low, calm young man, intense and controlled",
        car: "saber-v12",
        lines: &[("select", "Stay out of my way."), ("start", "The night is mine."), ("overtake", "Behind me, where you belong."), ("win", "As expected."), ("lose", "Hm. You earned that."), ("burst", "Dragon Fang!")],
    },
    Character {
        id: "mizuki",
        name: "Mizuki Aoi",
        house: "tide",
        title: "Moonlit Strategist",
        bio: "Engineer, tactician and the calmest person in any paddock. She reads a race like a chessboard.",
        look: "young woman, 20s, long straight silver-blue hair, light blue eyes, thin glasses, white and light-blue engineer jacket, gentle smile, tablet in hand",
        voice: "soft, composed young woman, warm and clever",
        car: "mirage-lm",
        lines: &[("select", "Everything is going to plan."), ("start", "Calm water runs fastest."), ("overtake", "Pardon me."), ("win", "Exactly as calculated."), ("lose", "Interesting. I'll adjust."), ("burst", "Moonlit Tide.")],
    },
    Character {
        id: "shion",
        name: "Shion Umi",
        house: "tide",
        title: "Keeper of the Deep",
        bio: "A shrine heir from a harbour town who drives as if the sea itself is pushing her. Few words, cold stare.",
        look: "young woman, late teens, long dark navy hair with a white ribbon, deep blue eyes, shrine-maiden inspired racing outfit in navy and white, stoic expression",
        voice: "quiet, cool young woman, measured and mysterious",
        car: "halcyon-e",
        lines: &[("select", "The tide decides."), ("start", "Sink or swim."), ("overtake", "Drowned out."), ("win", "The sea is patient. So am I."), ("lose", "The current turned."), ("burst", "Abyssal Lock.")],
    },
    Character {
        id: "hayate",
        name: "Hayate Kaze",
        house: "gale",
        title: "Fastest Grin in the City",
        bio: "A courier who started racing to make deliveries on time and never stopped. Jokes all the way to the line.",
        look: "young man, early 20s, messy light green hair, green eyes, big grin, white hoodie with light green trim under a racing vest, goggles on forehead",
        voice: "cheerful, cocky young man, quick and funny",
        car: "solenne-spyder",
        lines: &[("select", "Wind's on my side today!"), ("start", "Catch me if you can!"), ("overtake", "See ya!"), ("win", "Delivered, right on time!"), ("lose", "Okay, okay, rematch!"), ("burst", "Tempest Step!")],
    },
    Character {
        id: "sora",
        name: "Sora Tsubasa",
        house: "gale",
        title: "Skybreaker",
        bio: "An aerospace prodigy who treats the track as a runway. Elegant, precise, a little vain.",
        look: "young woman, 20s, shoulder-length white hair with sky-blue tips, grey eyes, sleek white flight-suit style racing outfit with sky-blue lines, elegant pose",
        voice: "clear, elegant young woman, confident and graceful",
        car: "vanta-r",
        lines: &[("select", "Clear skies ahead."), ("start", "Prepare for takeoff."), ("overtake", "Out of my airspace."), ("win", "Flawless, as always."), ("lose", "Turbulence. It happens."), ("burst", "Skybreak!")],
    },
    Character {
        id: "gouki",
        name: "Gouki Iwa",
        house: "terra",
        title: "The Iron Wall",
        bio: "A giant mechanic with a soft heart who builds every car he drives. Nobody gets past him in a corner.",
        look: "tall muscular man, late 20s, short brown hair, stubble, kind brown eyes, mechanic overalls tied at the waist over a black tank top, wrench on shoulder",
        voice: "deep, friendly man, steady and reassuring",
        car: "aurelia-gt",
        lines: &[("select", "Built her myself."), ("start", "Steady hands, heavy foot."), ("overtake", "Coming through!"), ("win", "Solid as a rock."), ("lose", "Back to the garage, then."), ("burst", "Titan Wall!")],
    },
    Character {
        id: "rin",
        name: "Rin Daichi",
        house: "terra",
        title: "Song of the Mountain",
        bio: "Grew up on the mountain passes, drives by feel and sings to her car. Kind until the last lap.",
        look: "young woman, early 20s, wavy chestnut hair in a side braid with small leaf clips, warm green eyes, earthy olive racing jacket with gold-brown accents, bright smile",
        voice: "warm, sweet young woman, gentle but determined",
        car: "ronin-gtx",
        lines: &[("select", "Let's go for a drive!"), ("start", "Breathe in, then go."), ("overtake", "Sorry, sorry!"), ("win", "The mountain sang for me today."), ("lose", "That was a beautiful race."), ("burst", "Earthsong!")],
    },
];

pub fn character(id: &str) -> Option<&'static Character> {
    CAST.iter().find(|c| c.id == id)
}
