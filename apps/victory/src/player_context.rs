//! What the player is in, on foot or in a vehicle, read from the title and told to the second keyboard and
//! mouse layout (`kbm` in `victory_hle::modules::gameinput`, `VICTORY_KBM_PC` set to its word): the right trigger
//! shoots on foot and accelerates in a vehicle, so that layout has two tables and has to know which one counts.
//!
//! Ported from mandy (GPL-3.0): its `player_context.rs`, and the two places of its `game_actions.rs` this needs
//! (the credit is in `kbm`'s module documentation).
//!
//! A thread of ours reads a few words of the title's memory every 16 ms, through `ReadProcessMemory` on the own
//! process (a page that is gone is a failed read, not a fault). Nothing is written to the title and none of its
//! code is called. The two globals it reads, the player's ped and the player's vehicle, are found once before
//! the title starts, each by a short pattern of the title's code that must be in it exactly once; never by an
//! address.
//!
//! What says "in a vehicle", the first of these that there is:
//!
//! - `VICTORY_KBM_PED_VEHICLE_AT=0x<offset>`: a field of the player's ped that points at its vehicle and is null
//!   on foot (for a measured offset; none is known).
//! - `VICTORY_KBM_VEHICLE_AT=0x<offset in the image>`: a global of the title that holds the player's vehicle and
//!   is null on foot. Without the variable this is the global found by its pattern; `VICTORY_KBM_VEHICLE_AT=off`
//!   leaves it unused. That global is read from the title's code; mandy had not yet seen it in the running
//!   title, so every change is logged, with warnings when the ped's speed or the vehicle's distance disagree.
//! - `VICTORY_KBM_SPEED=1`: how fast the ped moves ([`SpeedRule`]). It only ever says "in a vehicle", and only
//!   once the ped has been faster than anyone runs for a second, so it is off unless asked for: the keys' meaning
//!   would change in the middle of a drive. It always runs as a check of the two above, into the log.
//!
//! With none of them the context stays unknown, and the layout is the on-foot one with Caps Lock as the switch.
//! (mandy's dump of the player's ped, for measuring, is not ported: it writes the title's memory to files.)

use std::time::{Duration, Instant};

use victory_hle::modules::gameinput::{self, PlayerContext};

/// The thread's step.
const TICK: Duration = Duration::from_millis(16);
/// A change of what is read counts once it was read so many times in a row.
const STEADY_READS: u32 = 3;
/// Where an entity keeps its position (`vmovaps xmm0, [rax + 70h]` in the pattern of the player's ped).
const ENTITY_POSITION_AT: usize = 0x70;
/// `IMAGE_SCN_MEM_EXECUTE`: the sections the patterns are looked for in.
const SCN_MEM_EXECUTE: u32 = 0x2000_0000;

/// The own process's memory, read without faulting.
mod mem {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn ReadProcessMemory(
            process: isize,
            address: usize,
            buffer: *mut u8,
            size: usize,
            read: *mut usize,
        ) -> i32;
    }

    /// Fills `out` from `address`; false when any part is not readable.
    pub fn read(address: usize, out: &mut [u8]) -> bool {
        let mut got = 0usize;
        // SAFETY: a read of the own process into a buffer of `out.len()` bytes.
        let ok = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                address,
                out.as_mut_ptr(),
                out.len(),
                &mut got,
            )
        };
        ok != 0 && got == out.len()
    }

    pub fn read_u64(address: usize) -> Option<u64> {
        let mut b = [0u8; 8];
        read(address, &mut b).then(|| u64::from_le_bytes(b))
    }
}

/// A pattern of code bytes: two hexadecimal digits a byte, `??` any byte.
struct Pattern(Vec<Option<u8>>);

impl Pattern {
    /// From text like `"8B 86 ?? ?? 00 00"`. A pattern with no byte to look for is none.
    fn parse(text: &str) -> Option<Pattern> {
        let bytes = text
            .split_ascii_whitespace()
            .map(|token| match token {
                "??" => Some(None),
                t if t.len() == 2 && t.bytes().all(|c| c.is_ascii_hexdigit()) => {
                    u8::from_str_radix(t, 16).ok().map(Some)
                }
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        bytes.iter().any(Option::is_some).then_some(Pattern(bytes))
    }

    /// Whether `bytes` begins with the pattern.
    fn matches(&self, bytes: &[u8]) -> bool {
        bytes.len() >= self.0.len()
            && self
                .0
                .iter()
                .zip(bytes)
                .all(|(want, have)| want.is_none_or(|w| w == *have))
    }

    /// The offsets in `code` the pattern is at, in order, `limit` of them at most.
    fn find(&self, code: &[u8], limit: usize) -> Vec<usize> {
        let mut found = Vec::new();
        // The first byte that is not `??` leads the search.
        let Some((lead, byte)) = self
            .0
            .iter()
            .enumerate()
            .find_map(|(i, b)| b.map(|b| (i, b)))
        else {
            return found;
        };
        let mut from = lead;
        while found.len() < limit && from < code.len() {
            let Some(step) = memchr::memchr(byte, &code[from..]) else {
                break;
            };
            let start = from + step - lead;
            if self.matches(&code[start..]) {
                found.push(start);
            }
            from += step + 1;
        }
        found
    }
}

/// A place in the title's code and the global a 32-bit displacement in it points at.
struct Place {
    what: &'static str,
    pattern: &'static str,
    /// The displacement's offset in the pattern, and the offset it counts from (the next instruction's).
    at: usize,
    next: usize,
}

/// The function that gives the player's position: sub rsp, 38h; mov rax, [player's ped]; mov rdx, rcx;
/// test rax, rax; je +1Bh; vmovaps xmm0, [rax + 70h].
const PED: Place = Place {
    what: "the function that gives the player's position",
    pattern: "48 83 EC 38 48 8B 05 ?? ?? ?? ?? 48 89 CA 48 85 C0 74 1B C5 F8 28 40 70",
    at: 7,
    next: 11,
};

/// The function that records the vehicle the player is in: push rsi, rdi; sub rsp, 38h; mov rsi, rcx;
/// lea rcx, [player's vehicle]; mov rdx, rsi; call (set the reference); test rsi, rsi; je; mov rcx, rsi; call;
/// test al, al; jne.
const VEHICLE: Place = Place {
    what: "the function that records the vehicle the player is in",
    pattern: "56 57 48 83 EC 38 48 89 CE 48 8D 0D ?? ?? ?? ?? 48 89 F2 E8 ?? ?? ?? ?? 48 85 F6 0F 84 ?? ?? ?? ?? \
              48 89 F1 E8 ?? ?? ?? ?? 84 C0 0F 85",
    at: 12,
    next: 16,
};

/// The two globals' offsets in the image, as found; what was not found says why.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Found {
    ped: Option<usize>,
    vehicle: Option<usize>,
    missing: Vec<String>,
}

/// The global `place` points at in an image whose executable sections are `code` (offset in the image, bytes)
/// and whose size is `image_size`, if the place is in the code exactly once and points inside the image.
fn resolve(place: &Place, code: &[(usize, &[u8])], image_size: usize) -> Result<usize, String> {
    let pattern = Pattern::parse(place.pattern)
        .ok_or_else(|| format!("{}: its pattern does not read", place.what))?;
    let mut found = None;
    for &(start, bytes) in code {
        for offset in pattern.find(bytes, 2) {
            if found.is_some() {
                return Err(format!("{}: its code is there more than once", place.what));
            }
            found = Some((start + offset, &bytes[offset..]));
        }
    }
    let (at, here) =
        found.ok_or_else(|| format!("{}: its code is not in this executable", place.what))?;
    let disp = here
        .get(place.at..place.at + 4)
        .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| format!("{}: its code is cut short", place.what))?;
    let target = (at + place.next) as i64 + i64::from(disp);
    usize::try_from(target)
        .ok()
        .filter(|t| *t > 0 && t + 8 <= image_size)
        .ok_or_else(|| format!("{}: it does not lead inside the image", place.what))
}

/// Both globals of an image whose executable sections are `code`.
fn resolve_all(code: &[(usize, &[u8])], image_size: usize) -> Found {
    let mut found = Found::default();
    match resolve(&PED, code, image_size) {
        Ok(at) => found.ped = Some(at),
        Err(why) => found.missing.push(why),
    }
    match resolve(&VEHICLE, code, image_size) {
        Ok(at) => found.vehicle = Some(at),
        Err(why) => found.missing.push(why),
    }
    found
}

/// The executable sections of an image as (offset in the image, length) that lie inside it.
fn code_sections(info: &victory_pe::ImageInfo) -> impl Iterator<Item = &victory_pe::SectionInfo> {
    info.sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
        .filter(move |s| {
            u64::from(s.rva) + u64::from(s.virtual_size) <= u64::from(info.size_of_image)
        })
}

/// The globals of the image mapped at `base`. Reads the image's code and changes nothing.
///
/// # Safety
/// `base` is the mapped image `info` describes, and nothing writes its code meanwhile (none of it runs yet).
unsafe fn find(base: usize, info: &victory_pe::ImageInfo) -> Found {
    let code: Vec<(usize, &[u8])> = code_sections(info)
        .map(|s| {
            let (start, len) = (s.rva as usize, s.virtual_size as usize);
            // SAFETY: a section of the mapped image, readable, which nothing writes now.
            (start, unsafe {
                std::slice::from_raw_parts((base + start) as *const u8, len)
            })
        })
        .collect();
    resolve_all(&code, info.size_of_image as usize)
}

/// A number as the switches give it: `0x1a2b` or `6699`.
fn parse_offset(text: &str) -> Option<usize> {
    let text = text.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => usize::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// What the switches ask for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Settings {
    /// `VICTORY_KBM_PED_VEHICLE_AT`.
    ped_field: Option<usize>,
    /// `VICTORY_KBM_VEHICLE_AT`: an offset in the image, or `off` (`Some(None)`).
    global: Option<Option<usize>>,
    /// `VICTORY_KBM_SPEED=1`.
    speed: bool,
}

impl Settings {
    fn parse(ped_field: Option<&str>, global: Option<&str>, speed: Option<&str>) -> Settings {
        Settings {
            ped_field: ped_field
                .and_then(parse_offset)
                .filter(|at| *at < 0x10_0000),
            global: global.and_then(|text| match text.trim() {
                "off" | "0" => Some(None),
                text => parse_offset(text).map(Some),
            }),
            speed: speed.is_some_and(|v| v.trim() == "1"),
        }
    }

    fn from_env() -> Settings {
        let var = |name: &str| std::env::var(name).ok();
        Settings::parse(
            var("VICTORY_KBM_PED_VEHICLE_AT").as_deref(),
            var("VICTORY_KBM_VEHICLE_AT").as_deref(),
            var("VICTORY_KBM_SPEED").as_deref(),
        )
    }
}

/// What says whether the player is in a vehicle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    /// A field of the player's ped that points at its vehicle (offset in the ped).
    PedField(usize),
    /// A global of the title that holds the player's vehicle (offset in the image).
    Global(usize),
    /// How fast the ped moves.
    Speed,
    Nothing,
}

impl Source {
    /// The first there is: the measured field, the global (named, or found unless turned off), the speed.
    fn pick(settings: &Settings, found_global: Option<usize>) -> Source {
        let global = match settings.global {
            Some(named) => named,
            None => found_global,
        };
        match (settings.ped_field, global) {
            (Some(at), _) => Source::PedField(at),
            (None, Some(at)) => Source::Global(at),
            (None, None) if settings.speed => Source::Speed,
            (None, None) => Source::Nothing,
        }
    }

    fn describe(&self) -> String {
        match self {
            Source::PedField(at) => {
                format!("the ped's field at {at:#x} (VICTORY_KBM_PED_VEHICLE_AT)")
            }
            Source::Global(at) => {
                format!("the title's global of the player's vehicle, at {at:#x} in the image")
            }
            Source::Speed => "the ped's speed (VICTORY_KBM_SPEED=1)".into(),
            Source::Nothing => "nothing".into(),
        }
    }
}

/// What a word that should point at the player's vehicle says: null is on foot, an address is in a vehicle, and
/// a read that failed or anything else says nothing.
fn pointer_says(word: Option<u64>) -> PlayerContext {
    match word {
        Some(0) => PlayerContext::OnFoot,
        Some(p) if (0x1_0000..0x8000_0000_0000).contains(&p) => PlayerContext::InVehicle,
        _ => PlayerContext::Unknown,
    }
}

/// A read counts once it is the same [`STEADY_READS`] times in a row: we read while the title writes.
#[derive(Clone, Copy, Debug)]
struct Steady {
    shown: PlayerContext,
    seen: PlayerContext,
    times: u32,
}

impl Default for Steady {
    fn default() -> Steady {
        Steady {
            shown: PlayerContext::Unknown,
            seen: PlayerContext::Unknown,
            times: 0,
        }
    }
}

impl Steady {
    fn step(&mut self, read: PlayerContext) -> PlayerContext {
        if read == self.shown {
            self.times = 0;
        } else if read == self.seen && self.times > 0 {
            self.times += 1;
            if self.times >= STEADY_READS {
                self.shown = read;
                self.times = 0;
            }
        } else {
            self.seen = read;
            self.times = 1;
        }
        self.shown
    }
}

/// The speed rule: a ped that moves faster than anyone runs is in a vehicle.
///
/// The ped's position is taken about every [`SpeedRule::WINDOW`] and gives a speed over the ground (the title
/// moves the ped 30 times a second, so a shorter step would read 0 and double by turns). At
/// [`SpeedRule::FAST`] or more (12 m/s, 43 km/h; a sprint is about 7 m/s, assuming the world is in metres) for
/// [`SpeedRule::PROVEN`] without a break, the ped is driving, and stays so until it has not been that fast for
/// [`SpeedRule::HOLD`].
///
/// Its limits: it never says "on foot" (a car at a red light and a ped standing look the same), so below that
/// speed it says nothing; it cannot see a drive begin, so it never switches to driving from a standstill and the
/// first metres of every drive are on the on-foot keys; a ped carried at that speed without driving (a passenger,
/// a train's roof) counts as driving; a fall is left out (more down than along), and so is a jump of the position
/// (a teleport, a respawn: more than [`SpeedRule::JUMP`]), which also ends a drive.
#[derive(Clone, Copy, Debug, Default)]
struct SpeedRule {
    /// The position the next speed is measured from, and its time (seconds).
    from: Option<([f32; 3], f64)>,
    /// The speed last measured, metres a second over the ground.
    speed: f32,
    /// Since when the ped has been fast without a break, and when it last was.
    fast_since: Option<f64>,
    fast_last: Option<f64>,
    proven: bool,
}

impl SpeedRule {
    const WINDOW: f64 = 0.2;
    const FAST: f32 = 12.0;
    const JUMP: f32 = 120.0;
    const PROVEN: f64 = 1.0;
    const HOLD: f64 = 3.0;

    /// Takes the ped's position at `t` seconds.
    fn step(&mut self, position: [f32; 3], t: f64) {
        let Some((from, at)) = self.from else {
            self.from = Some((position, t));
            return;
        };
        let dt = t - at;
        if dt < Self::WINDOW {
            return;
        }
        self.from = Some((position, t));
        // A gap (the thread or the title stood still): no speed from it.
        if dt > 1.0 {
            self.lost();
            return;
        }
        let along = (position[0] - from[0]).hypot(position[1] - from[1]) / dt as f32;
        let down = (position[2] - from[2]).abs() / dt as f32;
        if along > Self::JUMP || down > Self::JUMP {
            self.lost();
            return;
        }
        self.speed = along;
        if along >= Self::FAST && down <= along {
            self.fast_since.get_or_insert(t);
            self.fast_last = Some(t);
            self.proven |= self
                .fast_since
                .is_some_and(|since| t - since >= Self::PROVEN);
        } else if !self.proven {
            self.fast_since = None;
        }
        if self.fast_last.is_some_and(|last| t - last > Self::HOLD) {
            self.lost();
        }
    }

    /// No position (no ped), a gap or a jump: nothing is known any more.
    fn lost(&mut self) {
        *self = SpeedRule {
            from: self.from,
            ..Default::default()
        };
    }

    fn reset(&mut self) {
        *self = SpeedRule::default();
    }

    /// Whether the ped is driving by this rule, at `t`.
    fn driving(&self, t: f64) -> bool {
        self.proven && self.fast_last.is_some_and(|last| t - last <= Self::HOLD)
    }
}

/// Where the title keeps what is read, as addresses in this run.
#[derive(Clone, Copy, Debug)]
struct Reader {
    base: usize,
    /// The global that holds the player's ped.
    ped_at: Option<usize>,
    /// The global that holds the player's vehicle, when one is known (also when it is not the source: the log's
    /// checks use it).
    vehicle_at: Option<usize>,
    source: Source,
}

impl Reader {
    fn ped(&self) -> Option<usize> {
        let ped = mem::read_u64(self.ped_at?)? as usize;
        (ped > 0x10000).then_some(ped)
    }

    fn vehicle(&self) -> Option<usize> {
        let vehicle = mem::read_u64(self.vehicle_at?)? as usize;
        (vehicle > 0x10000).then_some(vehicle)
    }

    fn position(entity: usize) -> Option<[f32; 3]> {
        let mut b = [0u8; 12];
        if !mem::read(entity + ENTITY_POSITION_AT, &mut b) {
            return None;
        }
        let v: [f32; 3] = std::array::from_fn(|i| {
            f32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]])
        });
        v.iter()
            .all(|c| c.is_finite() && c.abs() < 1.0e6)
            .then_some(v)
    }

    /// What the source says now. With no ped in the world (loading, the menus) nothing is known.
    fn context(&self, ped: Option<usize>, speed: &SpeedRule, t: f64) -> PlayerContext {
        if self.ped_at.is_some() && ped.is_none() {
            return PlayerContext::Unknown;
        }
        match self.source {
            Source::PedField(at) => ped.map_or(PlayerContext::Unknown, |ped| {
                pointer_says(mem::read_u64(ped + at))
            }),
            Source::Global(at) => pointer_says(mem::read_u64(self.base + at)),
            Source::Speed if speed.driving(t) => PlayerContext::InVehicle,
            Source::Speed | Source::Nothing => PlayerContext::Unknown,
        }
    }
}

fn say(line: &str) {
    eprintln!("VIctory: player context: {line}");
}

fn run(reader: Reader) {
    let start = Instant::now();
    let mut steady = Steady::default();
    let mut speed = SpeedRule::default();
    let mut told = PlayerContext::Unknown;
    // When each check last spoke (seconds): at most once in half a minute.
    let (mut fast_on_foot, mut far_vehicle) = (f64::MIN, f64::MIN);
    let mut tick = 0u64;
    loop {
        std::thread::sleep(TICK);
        tick += 1;
        let t = start.elapsed().as_secs_f64();
        let ped = reader.ped();
        if tick.is_multiple_of(4) {
            match ped.and_then(Reader::position) {
                Some(position) => speed.step(position, t),
                None => speed.reset(),
            }
        }
        let read = reader.context(ped, &speed, t);
        let shown = steady.step(read);
        gameinput::set_player_context(shown);
        if shown != told {
            told = shown;
            say(&format!(
                "{shown:?} at {t:.2} s (speed {:.1} m/s)",
                speed.speed
            ));
        }
        // The speed as a check of what is read: a ped this fast is not on foot.
        if shown == PlayerContext::OnFoot && speed.driving(t) && t - fast_on_foot > 30.0 {
            fast_on_foot = t;
            say(&format!(
                "on foot by {}, but the ped has moved at {:.0} m/s for over a second: what is read may be wrong",
                reader.source.describe(),
                speed.speed
            ));
        }
        // And where the vehicle is: one that stays behind when the ped walks off is not the one it is in.
        if tick.is_multiple_of(16)
            && shown == PlayerContext::InVehicle
            && t - far_vehicle > 30.0
            && let Some(away) = ped
                .and_then(Reader::position)
                .zip(reader.vehicle().and_then(Reader::position))
                .map(|(a, b)| (a[0] - b[0]).hypot(a[1] - b[1]))
            && away > 60.0
        {
            far_vehicle = t;
            say(&format!(
                "in a vehicle by what is read, but that vehicle is {away:.0} m from the ped"
            ));
        }
    }
}

/// Starts the reading thread when the keyboard and mouse layout follows the player's context
/// (`gameinput::player_context_wanted`): the two globals are looked for here, a pass over the image's code each.
///
/// # Safety
/// `base` is the title's executable `info` describes, mapped, and none of its code runs yet.
pub unsafe fn install(base: usize, info: &victory_pe::ImageInfo) {
    if !gameinput::player_context_wanted() {
        return;
    }
    let settings = Settings::from_env();
    let began = Instant::now();
    // SAFETY: forwarded from this function's contract.
    let found = unsafe { find(base, info) };
    let looked = began.elapsed();
    for line in &found.missing {
        println!("player context not found: {line}");
    }
    let size = info.size_of_image as usize;
    let source = match Source::pick(&settings, found.vehicle) {
        Source::Global(at) if at + 8 > size => {
            println!("player context VICTORY_KBM_VEHICLE_AT={at:#x} is not in the image: not used");
            Source::Nothing
        }
        source => source,
    };
    let named = match settings.global {
        Some(named) => named,
        None => found.vehicle,
    };
    let reader = Reader {
        base,
        ped_at: found.ped.map(|rva| base + rva),
        vehicle_at: named.filter(|rva| rva + 8 <= size).map(|rva| base + rva),
        source,
    };
    if source == Source::Nothing {
        println!(
            "player context not read: the on-foot keys, and Caps Lock switches to the driving keys by hand"
        );
        return;
    }
    println!(
        "player context read from {} ({} ms to find it): W accelerates and the mouse shoots in a vehicle",
        source.describe(),
        looked.as_millis()
    );
    let thread = std::thread::Builder::new().name("victory-player-context".into());
    if thread.spawn(move || run(reader)).is_err() {
        println!("player context the reading thread could not be started");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOOT: PlayerContext = PlayerContext::OnFoot;
    const CAR: PlayerContext = PlayerContext::InVehicle;
    const UNKNOWN: PlayerContext = PlayerContext::Unknown;

    #[test]
    fn offsets_and_switches_read() {
        assert_eq!(parse_offset("0x1a2B"), Some(0x1a2b));
        assert_eq!(parse_offset(" 0X10 "), Some(16));
        assert_eq!(parse_offset("4096"), Some(4096));
        for wrong in ["", "0x", "xyz", "-1", "0x1g"] {
            assert_eq!(parse_offset(wrong), None, "{wrong:?}");
        }
        assert_eq!(Settings::parse(None, None, None), Settings::default());
        let s = Settings::parse(Some("0xd10"), Some("0xab760c8"), Some("1"));
        assert_eq!(s.ped_field, Some(0xd10));
        assert_eq!(s.global, Some(Some(0xab7_60c8)));
        assert!(s.speed);
        // An offset in a ped is small; `off` turns the global off; what does not read is as unset.
        assert_eq!(
            Settings::parse(Some("0x7ff600001000"), None, None).ped_field,
            None
        );
        assert_eq!(
            Settings::parse(None, Some("off"), Some("0")).global,
            Some(None)
        );
        assert_eq!(
            Settings::parse(None, Some("what"), Some("yes")),
            Settings::default()
        );
    }

    #[test]
    fn the_source_is_the_first_there_is() {
        let none = Settings::default();
        assert_eq!(Source::pick(&none, None), Source::Nothing);
        assert_eq!(Source::pick(&none, Some(0x500)), Source::Global(0x500));
        let field = Settings {
            ped_field: Some(0x10),
            ..Default::default()
        };
        assert_eq!(Source::pick(&field, Some(0x500)), Source::PedField(0x10));
        let named = Settings {
            global: Some(Some(0x700)),
            speed: true,
            ..Default::default()
        };
        assert_eq!(Source::pick(&named, Some(0x500)), Source::Global(0x700));
        assert_eq!(Source::pick(&named, None), Source::Global(0x700));
        let off = Settings {
            global: Some(None),
            ..Default::default()
        };
        assert_eq!(Source::pick(&off, Some(0x500)), Source::Nothing);
        let speed = Settings {
            global: Some(None),
            speed: true,
            ..Default::default()
        };
        assert_eq!(Source::pick(&speed, Some(0x500)), Source::Speed);
        for source in [
            Source::Nothing,
            Source::Speed,
            Source::Global(1),
            Source::PedField(2),
        ] {
            assert!(!source.describe().is_empty());
        }
    }

    #[test]
    fn a_pointer_says_where_the_player_is() {
        assert_eq!(pointer_says(Some(0)), FOOT);
        assert_eq!(pointer_says(Some(0x1_4a3f_2c80)), CAR);
        // No read, or a word that is no address: nothing.
        assert_eq!(pointer_says(None), UNKNOWN);
        assert_eq!(pointer_says(Some(7)), UNKNOWN);
        assert_eq!(pointer_says(Some(u64::MAX)), UNKNOWN);
    }

    #[test]
    fn a_read_counts_after_three_in_a_row() {
        let mut s = Steady::default();
        assert_eq!(s.step(UNKNOWN), UNKNOWN);
        assert_eq!(s.step(FOOT), UNKNOWN);
        assert_eq!(s.step(FOOT), UNKNOWN);
        assert_eq!(s.step(FOOT), FOOT);
        // One odd read (the title was writing) changes nothing, nor do two.
        assert_eq!(s.step(CAR), FOOT);
        assert_eq!(s.step(FOOT), FOOT);
        assert_eq!(s.step(CAR), FOOT);
        assert_eq!(s.step(CAR), FOOT);
        assert_eq!(s.step(UNKNOWN), FOOT);
        assert_eq!(s.step(CAR), FOOT);
        assert_eq!(s.step(CAR), FOOT);
        assert_eq!(s.step(CAR), CAR);
        assert_eq!(s.step(CAR), CAR);
    }

    /// A ped that moves `speed` metres a second along x (and `fall` down) from `t0` to `t1`, sampled every 64 ms.
    fn travel(rule: &mut SpeedRule, at: &mut [f32; 3], t0: f64, t1: f64, speed: f32, fall: f32) {
        let mut t = t0;
        while t < t1 {
            at[0] += speed * 0.064;
            at[2] -= fall * 0.064;
            t += 0.064;
            rule.step(*at, t);
        }
    }

    #[test]
    fn the_speed_rule_never_drives_from_a_standstill() {
        let mut rule = SpeedRule::default();
        let mut at = [100.0, 200.0, 30.0];
        // Standing, walking, sprinting: never driving, however long.
        for speed in [0.0, 1.5, 7.5, 11.0] {
            travel(&mut rule, &mut at, 0.0, 30.0, speed, 0.0);
            assert!(!rule.driving(30.0), "{speed} m/s");
            assert!(
                (rule.speed - speed).abs() < 0.5,
                "{} for {speed}",
                rule.speed
            );
            rule.reset();
        }
        // Fast for less than a second (thrown by a car): not driving.
        travel(&mut rule, &mut at, 0.0, 0.7, 25.0, 0.0);
        travel(&mut rule, &mut at, 0.7, 5.0, 0.0, 0.0);
        assert!(!rule.driving(5.0));
        // A fall: fast, but more down than along.
        rule.reset();
        travel(&mut rule, &mut at, 0.0, 4.0, 14.0, 40.0);
        assert!(!rule.driving(4.0));
        // A teleport: one jump, then standing.
        rule.reset();
        travel(&mut rule, &mut at, 0.0, 1.0, 0.0, 0.0);
        at[0] += 2000.0;
        travel(&mut rule, &mut at, 1.0, 5.0, 0.0, 0.0);
        assert!(!rule.driving(5.0));
    }

    #[test]
    fn the_speed_rule_sees_a_drive_once_it_is_fast_and_lets_go_after_it() {
        let mut rule = SpeedRule::default();
        let mut at = [0.0, 0.0, 0.0];
        // Pulling away: not yet. At 20 m/s for over a second: driving.
        travel(&mut rule, &mut at, 0.0, 2.0, 6.0, 0.0);
        assert!(!rule.driving(2.0));
        travel(&mut rule, &mut at, 2.0, 2.8, 20.0, 0.0);
        assert!(!rule.driving(2.8), "not yet a second");
        travel(&mut rule, &mut at, 2.8, 4.0, 20.0, 0.0);
        assert!(rule.driving(4.0));
        // Slowing for a corner keeps it; three seconds below the speed end it.
        travel(&mut rule, &mut at, 4.0, 6.0, 5.0, 0.0);
        assert!(rule.driving(6.0));
        travel(&mut rule, &mut at, 6.0, 8.0, 20.0, 0.0);
        travel(&mut rule, &mut at, 8.0, 12.0, 0.0, 0.0);
        assert!(!rule.driving(12.0));
        // And a new drive has to prove itself again.
        travel(&mut rule, &mut at, 12.0, 12.6, 20.0, 0.0);
        assert!(!rule.driving(12.6));
        // A respawn in the middle of a drive ends it.
        travel(&mut rule, &mut at, 12.6, 15.0, 20.0, 0.0);
        assert!(rule.driving(15.0));
        at[1] += 900.0;
        travel(&mut rule, &mut at, 15.0, 15.5, 0.0, 0.0);
        assert!(!rule.driving(15.5));
        // No ped: nothing is known.
        travel(&mut rule, &mut at, 15.5, 18.0, 20.0, 0.0);
        assert!(rule.driving(18.0));
        rule.reset();
        assert!(!rule.driving(18.0));
    }

    #[test]
    fn a_reader_reads_this_process() {
        // A made-up ped and vehicle in our own memory, and the two globals that point at them.
        let mut ped = vec![0u8; 0x1000];
        let mut vehicle = vec![0u8; 0x1000];
        for (entity, x) in [(&mut ped, 10.0f32), (&mut vehicle, 13.0)] {
            for (i, v) in [x, 20.0, 5.0].iter().enumerate() {
                let at = ENTITY_POSITION_AT + i * 4;
                entity[at..at + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
        let field = 0x898;
        let mut globals: Box<[u64; 2]> = Box::new([ped.as_ptr() as u64, 0]);
        let base = globals.as_mut_ptr() as usize;
        let reader = |source| Reader {
            base,
            ped_at: Some(base),
            vehicle_at: Some(base + 8),
            source,
        };
        let speed = SpeedRule::default();
        let r = reader(Source::Global(8));
        assert_eq!(r.ped(), Some(ped.as_ptr() as usize));
        assert_eq!(Reader::position(r.ped().unwrap()), Some([10.0, 20.0, 5.0]));
        // On foot: the global is null, and so is the ped's field.
        assert_eq!(r.context(r.ped(), &speed, 0.0), FOOT);
        assert_eq!(
            reader(Source::PedField(field)).context(r.ped(), &speed, 0.0),
            FOOT
        );
        assert_eq!(reader(Source::Speed).context(r.ped(), &speed, 0.0), UNKNOWN);
        assert_eq!(
            reader(Source::Nothing).context(r.ped(), &speed, 0.0),
            UNKNOWN
        );
        // In a vehicle.
        globals[1] = vehicle.as_ptr() as u64;
        ped[field..field + 8].copy_from_slice(&(vehicle.as_ptr() as u64).to_le_bytes());
        assert_eq!(r.context(r.ped(), &speed, 0.0), CAR);
        assert_eq!(r.vehicle(), Some(vehicle.as_ptr() as usize));
        assert_eq!(
            Reader::position(r.vehicle().unwrap()),
            Some([13.0, 20.0, 5.0])
        );
        assert_eq!(
            reader(Source::PedField(field)).context(r.ped(), &speed, 0.0),
            CAR
        );
        // No ped in the world: unknown, whatever the global holds.
        assert_eq!(r.context(None, &speed, 0.0), UNKNOWN);
        // A global that cannot be read: unknown.
        let gone = Reader {
            base: 0x10,
            ped_at: None,
            vehicle_at: None,
            source: Source::Global(8),
        };
        assert_eq!(gone.context(None, &speed, 0.0), UNKNOWN);
        assert_eq!(gone.vehicle(), None);
    }

    /// A pattern's bytes with its `??` filled from `fill`, in order (zero when `fill` runs out).
    fn bytes_of(pattern: &str, fill: &[u8]) -> Vec<u8> {
        let mut fill = fill.iter().copied();
        pattern
            .split_ascii_whitespace()
            .map(|t| u8::from_str_radix(t, 16).unwrap_or_else(|_| fill.next().unwrap_or(0)))
            .collect()
    }

    #[test]
    fn patterns_read_and_are_found_once() {
        assert!(Pattern::parse("8B 86 ?? ?? 00 00").is_some());
        for wrong in ["", "?? ??", "8B 8", "8B GG", "8B ?"] {
            assert!(Pattern::parse(wrong).is_none(), "{wrong:?}");
        }
        let p = Pattern::parse("?? 8B ?? 01").unwrap();
        assert_eq!(
            p.find(&[0x8B, 0x8B, 0x00, 0x01, 0x8B, 0x8B, 0x7F, 0x01], 4),
            [0, 4]
        );
        assert_eq!(
            p.find(&[0x8B, 0x8B, 0x00, 0x01, 0x8B, 0x8B, 0x7F, 0x01], 1),
            [0]
        );
        assert!(p.find(&[0x8B, 0x01], 4).is_empty());
        for place in [&PED, &VEHICLE] {
            let pattern = Pattern::parse(place.pattern).unwrap();
            // Enough fixed bytes to name a place, and the displacement is a wildcard.
            assert!(pattern.0.iter().flatten().count() >= 19, "{}", place.what);
            assert!(
                pattern.0[place.at..place.at + 4]
                    .iter()
                    .all(Option::is_none),
                "{}",
                place.what
            );
            assert!(place.next == place.at + 4, "{}", place.what);
        }
    }

    #[test]
    fn the_two_globals_are_found_in_code_by_their_places() {
        // Code at image offset 0x1000: the ped's place at +0x40, the vehicle's at +0x400.
        let mut code = vec![0xCCu8; 0x800];
        let ped = bytes_of(PED.pattern, &0x2000i32.to_le_bytes());
        code[0x40..0x40 + ped.len()].copy_from_slice(&ped);
        let vehicle = bytes_of(VEHICLE.pattern, &0x4321i32.to_le_bytes());
        code[0x400..0x400 + vehicle.len()].copy_from_slice(&vehicle);
        let found = resolve_all(&[(0x1000, &code[..])], 0x10_0000);
        assert!(found.missing.is_empty(), "{:?}", found.missing);
        assert_eq!(found.ped, Some(0x1000 + 0x40 + PED.next + 0x2000));
        assert_eq!(found.vehicle, Some(0x1000 + 0x400 + VEHICLE.next + 0x4321));
        // A place that points outside the image is not taken.
        let small = resolve_all(&[(0x1000, &code[..])], 0x2000);
        assert_eq!((small.ped, small.vehicle), (None, None));
        assert_eq!(small.missing.len(), 2);
        // A place that is there twice is not taken either, nor one that is not there.
        let mut twice = code.clone();
        twice[0x600..0x600 + ped.len()].copy_from_slice(&ped);
        let found = resolve_all(&[(0x1000, &twice[..])], 0x10_0000);
        assert_eq!(found.ped, None);
        assert!(
            found.missing[0].contains("more than once"),
            "{:?}",
            found.missing
        );
        assert!(found.vehicle.is_some());
        let found = resolve_all(&[(0x1000, &[0xCC; 64][..])], 0x10_0000);
        assert_eq!(
            (found.ped, found.vehicle, found.missing.len()),
            (None, None, 2)
        );
        // Across sections, a second copy counts too.
        let found = resolve_all(&[(0x1000, &code[..]), (0x9000, &code[..])], 0x10_0000);
        assert_eq!((found.ped, found.vehicle), (None, None));
    }

    /// With `VICTORY_GAME_DIR` set: some executable there (the title's) has each place exactly once in its
    /// executable sections, as read from the file. Nothing of it is kept.
    #[test]
    fn the_places_are_in_the_titles_executable_once() {
        let Some(dir) = std::env::var_os("VICTORY_GAME_DIR") else {
            return;
        };
        let mut best: Option<Found> = None;
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if !path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
            {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Ok(info) = victory_pe::ImageInfo::parse(&bytes) else {
                continue;
            };
            let code: Vec<(usize, &[u8])> = code_sections(&info)
                .filter_map(|s| {
                    let (from, len) = (
                        s.file_offset as usize,
                        s.file_size.min(s.virtual_size) as usize,
                    );
                    Some((s.rva as usize, bytes.get(from..from.checked_add(len)?)?))
                })
                .collect();
            let found = resolve_all(&code, info.size_of_image as usize);
            if found.ped.is_some() && found.vehicle.is_some() {
                best = Some(found);
                break;
            }
        }
        let found = best.expect("no executable in VICTORY_GAME_DIR has both places exactly once");
        assert!(found.missing.is_empty(), "{:?}", found.missing);
    }
}
