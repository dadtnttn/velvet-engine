//! Dense falling-sand grid for whole-screen pixel worlds (**ALPHA**).
//!
//! The sparse [`crate::World`] is an author tool: every cell access goes through a hash map and carries
//! temperature and pressure. A game whose whole world is simulated pixels (hundreds of thousands on screen,
//! millions in the map) needs the opposite trade: a flat array of 4-byte cells, a material table compiled
//! to plain numbers, reactions looked up in a 256×256 table, **dirty rectangles** per 64×64 chunk so only
//! what changed is visited, and chunks stepped on **several threads** in a four-colour checkerboard (a chunk
//! may touch cells up to half a chunk away, and chunks of the same colour are a whole chunk apart, so they
//! never meet).
//!
//! `y` grows downwards (row 0 is the top of the map), as on screen.
//!
//! ```
//! use velvet_cellular::dense::*;
//!
//! let mut mats = DenseMaterials::new();
//! let rock = mats.add(DMat::new("rock", Kind::Solid).color(90, 90, 100).hardness(120));
//! let sand = mats.add(DMat::new("sand", Kind::Powder).color(210, 190, 120).density(150));
//! let mut world = DenseWorld::new(256, 128, mats, 1);
//! world.fill_rect(0, 120, 256, 8, rock);
//! world.put(100, 10, sand);
//! for _ in 0..200 {
//!     world.step();
//! }
//! assert_eq!(world.get(100, 119).mat, sand);
//! ```

use std::sync::atomic::{AtomicI32, Ordering::Relaxed};

use rayon::prelude::*;

use crate::material::{MaterialDef, Phase};

/// Edge of a chunk, in cells.
pub const DCHUNK: i32 = 64;
/// The farthest a single cell update may reach from its own cell (must stay under half a chunk).
pub const MAX_REACH: i32 = 24;

/// Flag: the tick parity at which the cell was last updated.
pub const F_PARITY: u8 = 1;
/// Flag: a solid, powder or liquid that is on fire (`life` counts what is left to burn).
pub const F_BURNING: u8 = 2;
/// Flag: a liquid or gas drifting to the right (else to the left).
pub const F_DIR: u8 = 4;
/// Flags from this bit up are the game's.
pub const F_USER: u8 = 16;

/// Material tag: ignites what burns and boils what is wet (fire, lava).
pub const TAG_HOT: u32 = 1;
/// Material tag: puts out burning neighbours (water).
pub const TAG_WET: u32 = 2;
/// Tags from this bit up are the game's.
pub const TAG_USER: u32 = 1 << 8;

/// How a material moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Kind {
    /// Nothing (material 0).
    #[default]
    Empty,
    /// Stays where it is.
    Solid,
    /// Falls and piles up.
    Powder,
    /// Falls and spreads level.
    Liquid,
    /// Rises and spreads.
    Gas,
    /// Flames: rises, dies quickly, ignites.
    Fire,
}

/// One cell: four bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct DCell {
    /// Material (0 is empty).
    pub mat: u8,
    /// Which shade of the material's palette, and noise for the renderer.
    pub shade: u8,
    /// Lifetime left (gases, fire), or what is left to burn.
    pub life: u8,
    /// `F_*` flags.
    pub flags: u8,
}

impl DCell {
    /// The empty cell.
    pub const EMPTY: DCell = DCell {
        mat: 0,
        shade: 0,
        life: 0,
        flags: 0,
    };
}

/// A material of the dense grid: plain numbers, ready for the inner loop.
#[derive(Debug, Clone)]
pub struct DMat {
    /// Stable key (`"sand"`).
    pub key: String,
    /// Movement.
    pub kind: Kind,
    /// Heavier sinks through lighter (powders and liquids), lighter gases rise through heavier ones.
    pub density: u8,
    /// Resistance to digging and blasts: 0 gives way to anything, 255 never breaks.
    pub hardness: u8,
    /// Cells a liquid or gas may travel sideways in one step.
    pub flow: u8,
    /// Chance in 255 that a liquid or gas skips its sideways move (thick liquids), or that a powder refuses to
    /// slide diagonally (stiff powders).
    pub viscosity: u8,
    /// Cells fallen (or risen) per step.
    pub speed: u8,
    /// Chance in 255 of catching fire at each touch of something hot (0: does not burn).
    pub flammable: u8,
    /// How long it burns (the `life` given when it catches fire).
    pub burn_time: u8,
    /// What is left when it has burned (0: nothing).
    pub burn_into: u8,
    /// Lifetime range in life ticks (0: lives forever).
    pub life_min: u8,
    /// See `life_min`.
    pub life_max: u8,
    /// Chance in 255 per step of losing one life tick.
    pub life_rate: u8,
    /// What it becomes when its life ends (0: nothing).
    pub decay_into: u8,
    /// What a wet material becomes when it puts out a fire or touches something hot (0: stays).
    pub boil_into: u8,
    /// Base colour.
    pub rgb: [u8; 3],
    /// Shade spread around the base colour.
    pub variance: u8,
    /// Eight shades, made from `rgb` and `variance` by [`DenseMaterials::add`] unless given.
    pub palette: [[u8; 3]; 8],
    /// Light it gives off (0: none).
    pub glow: u8,
    /// `TAG_*` bits (the game's from [`TAG_USER`] up).
    pub tags: u32,
    custom_palette: bool,
}

impl DMat {
    /// A material with defaults for its kind.
    pub fn new(key: &str, kind: Kind) -> Self {
        Self {
            key: key.to_string(),
            kind,
            density: match kind {
                Kind::Empty => 0,
                Kind::Gas | Kind::Fire => 2,
                Kind::Liquid => 100,
                Kind::Powder => 150,
                Kind::Solid => 255,
            },
            hardness: match kind {
                Kind::Solid => 100,
                Kind::Powder => 10,
                _ => 0,
            },
            flow: match kind {
                Kind::Liquid => 6,
                Kind::Gas => 3,
                _ => 0,
            },
            viscosity: 0,
            speed: match kind {
                Kind::Powder | Kind::Liquid => 3,
                _ => 1,
            },
            flammable: 0,
            burn_time: 0,
            burn_into: 0,
            life_min: 0,
            life_max: 0,
            life_rate: 255,
            decay_into: 0,
            boil_into: 0,
            rgb: [200, 200, 200],
            variance: 10,
            palette: [[0; 3]; 8],
            glow: 0,
            tags: 0,
            custom_palette: false,
        }
    }

    /// A dense material from an author [`MaterialDef`] of the sparse world (phase, density, fire and colour carry
    /// over; the rest keeps the defaults of its kind).
    pub fn from_def(def: &MaterialDef) -> Self {
        let kind = match def.phase {
            Phase::Gas => Kind::Gas,
            Phase::Powder => Kind::Powder,
            Phase::Liquid => Kind::Liquid,
            Phase::Solid | Phase::Static => Kind::Solid,
            Phase::Plasma => Kind::Fire,
        };
        let mut m = DMat::new(&def.key, kind);
        m.density = (def.physics.density * 100.0).clamp(1.0, 255.0) as u8;
        if def.phase == Phase::Static {
            m.hardness = 255;
        }
        m.viscosity = (def.physics.viscosity.clamp(0.0, 1.0) * 255.0) as u8;
        if def.reaction.flammable {
            m.flammable = 40;
            m.burn_time = def.reaction.burn_life.clamp(1, 255) as u8;
        }
        if def.reaction.extinguishes {
            m.tags |= TAG_WET;
        }
        m.rgb = [def.color[0], def.color[1], def.color[2]];
        m.variance = def.color_variance;
        m
    }

    /// Base colour.
    pub fn color(mut self, r: u8, g: u8, b: u8) -> Self {
        self.rgb = [r, g, b];
        self
    }
    /// Shade spread.
    pub fn variance(mut self, v: u8) -> Self {
        self.variance = v;
        self
    }
    /// The eight shades, by hand.
    pub fn palette(mut self, p: [[u8; 3]; 8]) -> Self {
        self.palette = p;
        self.custom_palette = true;
        self
    }
    /// Density.
    pub fn density(mut self, d: u8) -> Self {
        self.density = d;
        self
    }
    /// Hardness.
    pub fn hardness(mut self, h: u8) -> Self {
        self.hardness = h;
        self
    }
    /// Sideways reach.
    pub fn flow(mut self, f: u8) -> Self {
        self.flow = f.min(MAX_REACH as u8 - 2);
        self
    }
    /// Viscosity (or stiffness of a powder).
    pub fn viscosity(mut self, v: u8) -> Self {
        self.viscosity = v;
        self
    }
    /// Fall speed.
    pub fn speed(mut self, s: u8) -> Self {
        self.speed = s.clamp(1, 8);
        self
    }
    /// Burns: chance in 255 per hot touch, burn time, and what is left.
    pub fn burns(mut self, chance: u8, time: u8, into: u8) -> Self {
        self.flammable = chance;
        self.burn_time = time.max(1);
        self.burn_into = into;
        self
    }
    /// Lives for a while: range of life ticks, chance in 255 per step of a tick passing, and what it becomes.
    pub fn lives(mut self, min: u8, max: u8, rate: u8, into: u8) -> Self {
        self.life_min = min.max(1);
        self.life_max = max.max(min).max(1);
        self.life_rate = rate;
        self.decay_into = into;
        self
    }
    /// What it becomes when boiled.
    pub fn boils_into(mut self, into: u8) -> Self {
        self.boil_into = into;
        self
    }
    /// Light.
    pub fn glow(mut self, g: u8) -> Self {
        self.glow = g;
        self
    }
    /// Adds tags.
    pub fn tag(mut self, t: u32) -> Self {
        self.tags |= t;
        self
    }
}

/// `a` beside `b` may become `a_to` beside `b_to`.
#[derive(Debug, Clone, Copy)]
pub struct Reaction {
    /// First material.
    pub a: u8,
    /// Second material.
    pub b: u8,
    /// What the first becomes.
    pub a_to: u8,
    /// What the second becomes.
    pub b_to: u8,
    /// Chance in 255 each time the pair is looked at.
    pub chance: u8,
}

/// The material table and its reactions.
#[derive(Debug, Clone)]
pub struct DenseMaterials {
    mats: Vec<DMat>,
    reactions: Vec<Reaction>,
    /// `[a * 256 + b]` → index into `reactions` plus one (0: none).
    table: Vec<u16>,
    inert: [bool; 256],
    /// The material flames are made of (the key `"fire"`; 0 when there is none).
    fire: u8,
    /// The material fire gives off (the key `"smoke"`; 0 when there is none).
    smoke: u8,
}

impl Default for DenseMaterials {
    fn default() -> Self {
        Self::new()
    }
}

impl DenseMaterials {
    /// A table with the empty material only.
    pub fn new() -> Self {
        let mut empty = DMat::new("empty", Kind::Empty);
        empty.rgb = [0, 0, 0];
        Self {
            mats: vec![empty],
            reactions: Vec::new(),
            table: vec![0; 65536],
            inert: [true; 256],
            fire: 0,
            smoke: 0,
        }
    }

    /// Adds a material and gives its id.
    pub fn add(&mut self, mut m: DMat) -> u8 {
        assert!(self.mats.len() < 256, "a dense grid holds 255 materials");
        if !m.custom_palette {
            for (i, shade) in m.palette.iter_mut().enumerate() {
                // Shades from darker to lighter around the base colour.
                let k = (i as i32 - 3) * m.variance as i32 / 3;
                for c in 0..3 {
                    shade[c] = (m.rgb[c] as i32 + k).clamp(0, 255) as u8;
                }
            }
        }
        let id = self.mats.len() as u8;
        match m.key.as_str() {
            "fire" => self.fire = id,
            "smoke" => self.smoke = id,
            _ => {}
        }
        self.mats.push(m);
        self.refresh_inert();
        id
    }

    /// Adds a reaction, seen from both sides.
    pub fn react(&mut self, a: u8, b: u8, a_to: u8, b_to: u8, chance: u8) {
        for (a, b, a_to, b_to) in [(a, b, a_to, b_to), (b, a, b_to, a_to)] {
            self.reactions.push(Reaction {
                a,
                b,
                a_to,
                b_to,
                chance,
            });
            self.table[a as usize * 256 + b as usize] = self.reactions.len() as u16;
        }
        self.refresh_inert();
    }

    fn refresh_inert(&mut self) {
        for (i, m) in self.mats.iter().enumerate() {
            let reacts = self.reactions.iter().any(|r| r.a as usize == i);
            self.inert[i] = m.kind == Kind::Empty
                || (m.kind == Kind::Solid && !reacts && m.life_max == 0 && m.tags & TAG_HOT == 0);
        }
    }

    /// Id of a key.
    pub fn id(&self, key: &str) -> Option<u8> {
        self.mats.iter().position(|m| m.key == key).map(|i| i as u8)
    }

    /// A material.
    #[inline]
    pub fn get(&self, id: u8) -> &DMat {
        &self.mats[id as usize]
    }

    /// A material, to change it (palettes, numbers) after it was added.
    pub fn get_mut(&mut self, id: u8) -> &mut DMat {
        &mut self.mats[id as usize]
    }

    /// How many materials, the empty one included.
    pub fn len(&self) -> usize {
        self.mats.len()
    }

    /// Never empty (material 0 is always there).
    pub fn is_empty(&self) -> bool {
        false
    }

    /// The reactions, one entry per side.
    pub fn reactions(&self) -> &[Reaction] {
        &self.reactions
    }
}

struct ChunkDirty {
    // The rectangle to visit this step (inclusive, world cells; empty when x0 > x1).
    cur: [i32; 4],
    // The rectangle being gathered for the next step.
    nx0: AtomicI32,
    ny0: AtomicI32,
    nx1: AtomicI32,
    ny1: AtomicI32,
}

impl ChunkDirty {
    fn new() -> Self {
        Self {
            cur: [i32::MAX, i32::MAX, i32::MIN, i32::MIN],
            nx0: AtomicI32::new(i32::MAX),
            ny0: AtomicI32::new(i32::MAX),
            nx1: AtomicI32::new(i32::MIN),
            ny1: AtomicI32::new(i32::MIN),
        }
    }
}

/// What a step did.
#[derive(Debug, Clone, Copy, Default)]
pub struct StepStats {
    /// Chunks with something to visit.
    pub active_chunks: u32,
    /// Cells inside the visited rectangles.
    pub visited_cells: u64,
}

/// The dense world.
pub struct DenseWorld {
    w: i32,
    h: i32,
    cw: i32,
    cells: Vec<DCell>,
    dirty: Vec<ChunkDirty>,
    /// The materials.
    pub mats: DenseMaterials,
    /// Steps so far.
    pub tick: u64,
    seed: u32,
    rng: u32,
    pool: Option<rayon::ThreadPool>,
    /// What the last step did.
    pub stats: StepStats,
}

#[derive(Clone, Copy)]
struct Shared {
    cells: *mut DCell,
    dirty: *const ChunkDirty,
    w: i32,
    h: i32,
    cw: i32,
}
// Chunks of one colour are stepped together and never touch the same cells; the dirty rectangles are atomics.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    #[inline(always)]
    fn inside(&self, x: i32, y: i32) -> bool {
        (x as u32) < self.w as u32 && (y as u32) < self.h as u32
    }
    #[inline(always)]
    unsafe fn cell(&self, x: i32, y: i32) -> *mut DCell {
        self.cells.add((y * self.w + x) as usize)
    }
    /// Marks the cell and its surroundings to be visited next step.
    #[inline(always)]
    fn wake(&self, x: i32, y: i32) {
        let (x0, y0, x1, y1) = (x - 2, y - 2, x + 2, y + 2);
        let (cx0, cy0) = ((x0.max(0)) >> 6, (y0.max(0)) >> 6);
        let (cx1, cy1) = ((x1.min(self.w - 1)) >> 6, (y1.min(self.h - 1)) >> 6);
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                let d = unsafe { &*self.dirty.add((cy * self.cw + cx) as usize) };
                let (ox, oy) = (cx << 6, cy << 6);
                let (lx0, ly0) = (x0.max(ox), y0.max(oy));
                let (lx1, ly1) = (x1.min(ox + 63), y1.min(oy + 63));
                if lx0 < d.nx0.load(Relaxed) {
                    d.nx0.fetch_min(lx0, Relaxed);
                }
                if ly0 < d.ny0.load(Relaxed) {
                    d.ny0.fetch_min(ly0, Relaxed);
                }
                if lx1 > d.nx1.load(Relaxed) {
                    d.nx1.fetch_max(lx1, Relaxed);
                }
                if ly1 > d.ny1.load(Relaxed) {
                    d.ny1.fetch_max(ly1, Relaxed);
                }
            }
        }
    }
}

struct Ctx<'a> {
    s: Shared,
    mats: &'a DenseMaterials,
    parity: u8,
    rng: u32,
}

const N8: [(i32, i32); 8] = [
    (0, -1),
    (1, 0),
    (0, 1),
    (-1, 0),
    (1, -1),
    (1, 1),
    (-1, 1),
    (-1, -1),
];

impl Ctx<'_> {
    #[inline(always)]
    fn rand(&mut self) -> u32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        x
    }

    /// A fresh cell of a material.
    #[inline(always)]
    fn fresh(&mut self, mat: u8) -> DCell {
        let m = self.mats.get(mat);
        let r = self.rand();
        let life = if m.life_max > 0 {
            m.life_min + ((r >> 8) % (m.life_max - m.life_min + 1) as u32) as u8
        } else {
            0
        };
        DCell {
            mat,
            shade: (r >> 16) as u8,
            life,
            flags: self.parity | if r & 1 == 1 { F_DIR } else { 0 },
        }
    }

    /// Whether a cell of `m` may move into `t`, swapping places with it.
    #[inline(always)]
    fn may_enter(&mut self, m: &DMat, t: DCell) -> bool {
        if t.mat == 0 {
            return true;
        }
        let tm = self.mats.get(t.mat);
        match (m.kind, tm.kind) {
            (Kind::Powder, Kind::Liquid) => m.density > tm.density && self.rand() & 3 != 0,
            (Kind::Powder | Kind::Liquid, Kind::Gas | Kind::Fire) => true,
            (Kind::Liquid, Kind::Liquid) => m.density > tm.density && self.rand() & 1 == 0,
            _ => false,
        }
    }

    #[inline(always)]
    unsafe fn swap(&self, x0: i32, y0: i32, x1: i32, y1: i32) {
        std::ptr::swap(self.s.cell(x0, y0), self.s.cell(x1, y1));
        self.s.wake(x0, y0);
        self.s.wake(x1, y1);
    }

    /// Sets a neighbour on fire.
    unsafe fn ignite(&mut self, x: i32, y: i32) {
        let p = self.s.cell(x, y);
        let n = *p;
        let nm = self.mats.get(n.mat);
        match nm.kind {
            // Solids, powders and liquids burn where they are (a burning liquid still flows).
            Kind::Solid | Kind::Powder | Kind::Liquid => {
                if n.flags & F_BURNING == 0 {
                    let jitter = (self.rand() >> 8) as u8 % (nm.burn_time / 3 + 1);
                    (*p).flags |= F_BURNING;
                    (*p).life = nm.burn_time - jitter;
                    self.s.wake(x, y);
                }
            }
            _ => {
                // Gases flash into flames that last as long as the fuel would.
                let fire = self.mats.fire;
                if fire != 0 {
                    let mut c = self.fresh(fire);
                    c.life = c.life.max(nm.burn_time);
                    *p = c;
                    self.s.wake(x, y);
                }
            }
        }
    }

    unsafe fn update(&mut self, x: i32, y: i32) {
        let p = self.s.cell(x, y);
        let mut c = *p;
        if self.mats.inert[c.mat as usize] && c.flags & F_BURNING == 0 {
            return;
        }
        if c.flags & F_PARITY == self.parity {
            // Already updated this step (it moved here), or woken on the parity it last rested at: next step.
            self.s.wake(x, y);
            return;
        }
        c.flags = (c.flags & !F_PARITY) | self.parity;
        let mats = self.mats;
        let m = mats.get(c.mat);

        // A life that runs out.
        if m.life_max > 0 {
            if (self.rand() >> 24) as u8 <= m.life_rate {
                if c.life <= 1 {
                    *p = if m.decay_into != 0 {
                        self.fresh(m.decay_into)
                    } else {
                        DCell::EMPTY
                    };
                    self.s.wake(x, y);
                    return;
                }
                c.life -= 1;
            }
            self.s.wake(x, y);
        }

        // On fire: flames around, the fire spreads, water puts it out, and in the end it is consumed.
        if c.flags & F_BURNING != 0 {
            self.s.wake(x, y);
            let r = self.rand();
            let (dx, dy) = N8[(r & 7) as usize];
            let (nx, ny) = (x + dx, y + dy);
            if self.s.inside(nx, ny) {
                let np = self.s.cell(nx, ny);
                let n = *np;
                let nm = mats.get(n.mat);
                if n.mat == 0 {
                    if mats.fire != 0 && r & 0x300 != 0 {
                        *np = self.fresh(mats.fire);
                        self.s.wake(nx, ny);
                    }
                } else if nm.tags & TAG_WET != 0 {
                    c.flags &= !F_BURNING;
                    c.life = 0;
                    if nm.boil_into != 0 {
                        *np = self.fresh(nm.boil_into);
                        self.s.wake(nx, ny);
                    }
                } else if nm.flammable != 0 && ((r >> 16) & 255) as u8 <= nm.flammable {
                    self.ignite(nx, ny);
                }
            }
            if c.flags & F_BURNING != 0 && (r >> 24) < 56 {
                if c.life <= 1 {
                    *p = if m.burn_into != 0 {
                        self.fresh(m.burn_into)
                    } else {
                        DCell::EMPTY
                    };
                    return;
                }
                c.life -= 1;
            }
        }

        // One neighbour a step: reactions, and heat.
        let r = self.rand();
        let (dx, dy) = N8[(r & 7) as usize];
        let (nx, ny) = (x + dx, y + dy);
        if self.s.inside(nx, ny) {
            let np = self.s.cell(nx, ny);
            let n = *np;
            let ri = mats.table[c.mat as usize * 256 + n.mat as usize];
            if ri != 0 {
                let re = mats.reactions[ri as usize - 1];
                if ((r >> 8) & 255) as u8 <= re.chance.saturating_sub(1) && re.chance != 0 {
                    if re.b_to != n.mat {
                        *np = if re.b_to == 0 {
                            DCell::EMPTY
                        } else {
                            self.fresh(re.b_to)
                        };
                    }
                    self.s.wake(nx, ny);
                    self.s.wake(x, y);
                    if re.a_to != c.mat {
                        *p = if re.a_to == 0 {
                            DCell::EMPTY
                        } else {
                            self.fresh(re.a_to)
                        };
                        return;
                    }
                }
            }
            if m.tags & TAG_HOT != 0 && n.mat != 0 {
                let nm = mats.get(n.mat);
                if nm.flammable != 0 && ((r >> 16) & 255) as u8 <= nm.flammable {
                    self.ignite(nx, ny);
                }
            }
        }

        *p = c;
        match m.kind {
            Kind::Powder => self.powder(x, y, m),
            Kind::Liquid => self.liquid(x, y, m, c),
            Kind::Gas => self.gas(x, y, m, c),
            Kind::Fire => self.fire(x, y, m),
            _ => {}
        }
    }

    unsafe fn fall(&mut self, x: i32, y: &mut i32, m: &DMat) -> bool {
        let mut moved = false;
        for _ in 0..m.speed {
            let ny = *y + 1;
            if ny >= self.s.h {
                break;
            }
            let t = *self.s.cell(x, ny);
            if !self.may_enter(m, t) {
                break;
            }
            self.swap(x, *y, x, ny);
            *y = ny;
            moved = true;
            if t.mat != 0 {
                break;
            }
        }
        moved
    }

    unsafe fn powder(&mut self, x: i32, mut y: i32, m: &DMat) {
        if self.fall(x, &mut y, m) {
            return;
        }
        if y + 1 >= self.s.h {
            return;
        }
        let r = self.rand();
        if m.viscosity != 0 && ((r >> 8) & 255) as u8 <= m.viscosity {
            return;
        }
        let first = if r & 1 == 0 { -1 } else { 1 };
        for dx in [first, -first] {
            let nx = x + dx;
            if !self.s.inside(nx, y + 1) {
                continue;
            }
            let t = *self.s.cell(nx, y + 1);
            if self.may_enter(m, t) {
                self.swap(x, y, nx, y + 1);
                return;
            }
        }
    }

    unsafe fn liquid(&mut self, x: i32, mut y: i32, m: &DMat, c: DCell) {
        if self.fall(x, &mut y, m) {
            return;
        }
        let r = self.rand();
        if y + 1 < self.s.h {
            let first = if r & 1 == 0 { -1 } else { 1 };
            for dx in [first, -first] {
                let nx = x + dx;
                if !self.s.inside(nx, y + 1) {
                    continue;
                }
                let t = *self.s.cell(nx, y + 1);
                if self.may_enter(m, t) {
                    self.swap(x, y, nx, y + 1);
                    return;
                }
            }
        }
        if m.viscosity != 0 && ((r >> 8) & 255) as u8 <= m.viscosity {
            self.s.wake(x, y);
            return;
        }
        // Sideways, as far as it is free, stopping at the first drop.
        let dir = if c.flags & F_DIR != 0 { 1 } else { -1 };
        let mut reach = 0;
        for k in 1..=m.flow as i32 {
            let nx = x + dir * k;
            if !self.s.inside(nx, y) {
                break;
            }
            let t = *self.s.cell(nx, y);
            if t.mat != 0 && !matches!(self.mats.get(t.mat).kind, Kind::Gas | Kind::Fire) {
                break;
            }
            reach = k;
            if y + 1 < self.s.h {
                let b = *self.s.cell(nx, y + 1);
                if b.mat == 0 || matches!(self.mats.get(b.mat).kind, Kind::Gas | Kind::Fire) {
                    break;
                }
            }
        }
        if reach > 0 {
            self.swap(x, y, x + dir * reach, y);
        } else {
            // Blocked: it turns round, and tries the other way next step if there is room.
            let p = self.s.cell(x, y);
            (*p).flags ^= F_DIR;
            let ox = x - dir;
            if self.s.inside(ox, y) && (*self.s.cell(ox, y)).mat == 0 {
                self.s.wake(x, y);
            }
        }
    }

    unsafe fn gas(&mut self, x: i32, y: i32, m: &DMat, c: DCell) {
        let r = self.rand();
        // Gases dawdle: a third of the time they stay.
        if r % 3 == 0 {
            self.s.wake(x, y);
            return;
        }
        if y > 0 {
            let first = if r & 2 == 0 { -1 } else { 1 };
            for dx in [0, first, -first] {
                let nx = x + dx;
                if !self.s.inside(nx, y - 1) {
                    continue;
                }
                let t = *self.s.cell(nx, y - 1);
                let enter = t.mat == 0 || {
                    let tm = self.mats.get(t.mat);
                    match tm.kind {
                        Kind::Liquid => true,
                        Kind::Gas | Kind::Fire => tm.density > m.density && r & 12 == 0,
                        Kind::Powder => r & 0xf0 == 0,
                        _ => false,
                    }
                };
                if enter {
                    self.swap(x, y, nx, y - 1);
                    return;
                }
            }
        }
        let dir = if c.flags & F_DIR != 0 { 1 } else { -1 };
        let mut reach = 0;
        for k in 1..=m.flow as i32 {
            let nx = x + dir * k;
            if !self.s.inside(nx, y) || (*self.s.cell(nx, y)).mat != 0 {
                break;
            }
            reach = k;
        }
        if reach > 0 {
            self.swap(x, y, x + dir * (1 + (r >> 8) as i32 % reach), y);
        } else {
            (*self.s.cell(x, y)).flags ^= F_DIR;
            self.s.wake(x, y);
        }
    }

    unsafe fn fire(&mut self, x: i32, y: i32, _m: &DMat) {
        let r = self.rand();
        // A little smoke.
        let smoke = self.mats.smoke;
        if smoke != 0 && r & 0x3f00 == 0 && y > 1 && (*self.s.cell(x, y - 1)).mat == 0 {
            *self.s.cell(x, y - 1) = self.fresh(smoke);
            self.s.wake(x, y - 1);
        }
        if r & 1 == 0 || y == 0 {
            return;
        }
        let dx = ((r >> 4) % 3) as i32 - 1;
        let nx = x + dx;
        if self.s.inside(nx, y - 1) && (*self.s.cell(nx, y - 1)).mat == 0 {
            self.swap(x, y, nx, y - 1);
        }
    }
}

impl DenseWorld {
    /// A world of `w`×`h` cells (rounded up to whole chunks), all empty. `threads` 0 uses every core; 1 steps on
    /// the calling thread.
    pub fn new(w: usize, h: usize, mats: DenseMaterials, threads: usize) -> Self {
        let cw = (w as i32 + DCHUNK - 1) / DCHUNK;
        let ch = (h as i32 + DCHUNK - 1) / DCHUNK;
        let (w, h) = (cw * DCHUNK, ch * DCHUNK);
        let pool = if threads == 1 {
            None
        } else {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .thread_name(|i| format!("dense-sim-{i}"))
                .build()
                .ok()
        };
        Self {
            w,
            h,
            cw,
            cells: vec![DCell::EMPTY; (w * h) as usize],
            dirty: (0..cw * ch).map(|_| ChunkDirty::new()).collect(),
            mats,
            tick: 0,
            seed: 0x9E37_79B9,
            rng: 0x1234_5677,
            pool,
            stats: StepStats::default(),
        }
    }

    /// Width in cells.
    #[inline]
    pub fn width(&self) -> i32 {
        self.w
    }

    /// Height in cells.
    #[inline]
    pub fn height(&self) -> i32 {
        self.h
    }

    /// Seeds the simulation's randomness.
    pub fn set_seed(&mut self, seed: u32) {
        self.seed = seed | 1;
        self.rng = seed.wrapping_mul(747796405) | 1;
    }

    /// All cells, row by row from the top.
    #[inline]
    pub fn cells(&self) -> &[DCell] {
        &self.cells
    }

    /// All cells, to fill a map in bulk (call [`Self::wake_all`] or [`Self::wake_rect`] after).
    pub fn cells_mut(&mut self) -> &mut [DCell] {
        &mut self.cells
    }

    /// Whether a cell is in the map.
    #[inline]
    pub fn inside(&self, x: i32, y: i32) -> bool {
        (x as u32) < self.w as u32 && (y as u32) < self.h as u32
    }

    /// A cell (empty outside the map).
    #[inline]
    pub fn get(&self, x: i32, y: i32) -> DCell {
        if self.inside(x, y) {
            self.cells[(y * self.w + x) as usize]
        } else {
            DCell::EMPTY
        }
    }

    /// The kind of what is at a cell (solid outside the map).
    #[inline]
    pub fn kind(&self, x: i32, y: i32) -> Kind {
        if self.inside(x, y) {
            self.mats.get(self.cells[(y * self.w + x) as usize].mat).kind
        } else {
            Kind::Solid
        }
    }

    /// Whether a body is stopped by the cell (solids and powders, and the map's edge).
    #[inline]
    pub fn blocks(&self, x: i32, y: i32) -> bool {
        matches!(self.kind(x, y), Kind::Solid | Kind::Powder)
    }

    /// The material of a cell.
    #[inline]
    pub fn mat_at(&self, x: i32, y: i32) -> &DMat {
        self.mats.get(self.get(x, y).mat)
    }

    fn shared(&mut self) -> Shared {
        Shared {
            cells: self.cells.as_mut_ptr(),
            dirty: self.dirty.as_ptr(),
            w: self.w,
            h: self.h,
            cw: self.cw,
        }
    }

    /// Marks a cell and its surroundings to be simulated.
    #[inline]
    pub fn wake(&mut self, x: i32, y: i32) {
        if self.inside(x, y) {
            self.shared().wake(x, y);
        }
    }

    /// Marks a rectangle to be simulated.
    pub fn wake_rect(&mut self, x: i32, y: i32, w: i32, h: i32) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w - 1).min(self.w - 1), (y + h - 1).min(self.h - 1));
        if x0 > x1 || y0 > y1 {
            return;
        }
        for cy in (y0 >> 6)..=(y1 >> 6) {
            for cx in (x0 >> 6)..=(x1 >> 6) {
                let d = &self.dirty[(cy * self.cw + cx) as usize];
                let (ox, oy) = (cx << 6, cy << 6);
                d.nx0.fetch_min(x0.max(ox), Relaxed);
                d.ny0.fetch_min(y0.max(oy), Relaxed);
                d.nx1.fetch_max(x1.min(ox + 63), Relaxed);
                d.ny1.fetch_max(y1.min(oy + 63), Relaxed);
            }
        }
    }

    /// Marks the whole map to be simulated (after generating it: what is at rest goes back to sleep by itself).
    pub fn wake_all(&mut self) {
        self.wake_rect(0, 0, self.w, self.h);
    }

    /// Puts every chunk to sleep.
    pub fn sleep_all(&mut self) {
        for d in &mut self.dirty {
            *d = ChunkDirty::new();
        }
    }

    /// Next random number of the world's own generator (for the game's cell-level randomness).
    #[inline]
    pub fn rand(&mut self) -> u32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        x
    }

    /// A fresh cell of a material: a random shade, and its lifetime if it has one.
    pub fn fresh(&mut self, mat: u8) -> DCell {
        let r = self.rand();
        let m = self.mats.get(mat);
        let life = if m.life_max > 0 {
            m.life_min + ((r >> 8) % (m.life_max - m.life_min + 1) as u32) as u8
        } else {
            0
        };
        DCell {
            mat,
            shade: (r >> 16) as u8,
            life,
            flags: if r & 1 == 1 { F_DIR } else { 0 },
        }
    }

    /// Writes a cell and wakes it (nothing outside the map).
    #[inline]
    pub fn set(&mut self, x: i32, y: i32, cell: DCell) {
        if self.inside(x, y) {
            self.cells[(y * self.w + x) as usize] = cell;
            self.shared().wake(x, y);
        }
    }

    /// Puts a fresh cell of a material.
    #[inline]
    pub fn put(&mut self, x: i32, y: i32, mat: u8) {
        if self.inside(x, y) {
            let c = if mat == 0 { DCell::EMPTY } else { self.fresh(mat) };
            self.cells[(y * self.w + x) as usize] = c;
            self.shared().wake(x, y);
        }
    }

    /// Sets a cell on fire if it burns. True when it caught.
    pub fn ignite(&mut self, x: i32, y: i32) -> bool {
        if !self.inside(x, y) {
            return false;
        }
        let c = self.get(x, y);
        if c.mat == 0 || self.mats.get(c.mat).flammable == 0 {
            return false;
        }
        let s = self.shared();
        let mut ctx = Ctx {
            s,
            mats: &self.mats,
            parity: (self.tick & 1) as u8,
            rng: self.rng | 1,
        };
        unsafe { ctx.ignite(x, y) };
        self.rng = ctx.rng;
        true
    }

    /// Fills a rectangle with fresh cells of a material.
    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, mat: u8) {
        for yy in y.max(0)..(y + h).min(self.h) {
            for xx in x.max(0)..(x + w).min(self.w) {
                let c = if mat == 0 { DCell::EMPTY } else { self.fresh(mat) };
                self.cells[(yy * self.w + xx) as usize] = c;
            }
        }
        self.wake_rect(x - 1, y - 1, w + 2, h + 2);
    }

    /// Fills a disc with fresh cells of a material.
    pub fn fill_circle(&mut self, cx: i32, cy: i32, r: i32, mat: u8) {
        for yy in (cy - r).max(0)..=(cy + r).min(self.h - 1) {
            for xx in (cx - r).max(0)..=(cx + r).min(self.w - 1) {
                if (xx - cx) * (xx - cx) + (yy - cy) * (yy - cy) <= r * r {
                    let c = if mat == 0 { DCell::EMPTY } else { self.fresh(mat) };
                    self.cells[(yy * self.w + xx) as usize] = c;
                }
            }
        }
        self.wake_rect(cx - r - 1, cy - r - 1, 2 * r + 3, 2 * r + 3);
    }

    /// Counts the cells of a material in a rectangle.
    pub fn count(&self, x: i32, y: i32, w: i32, h: i32, mat: u8) -> usize {
        let mut n = 0;
        for yy in y.max(0)..(y + h).min(self.h) {
            let row = &self.cells[(yy * self.w) as usize..];
            for xx in x.max(0)..(x + w).min(self.w) {
                n += (row[xx as usize].mat == mat) as usize;
            }
        }
        n
    }

    /// One step of the simulation: every dirty rectangle is visited, chunk colours in turn, the chunks of a
    /// colour on several threads.
    pub fn step(&mut self) {
        let parity = (self.tick & 1) as u8;
        let mut phases: [Vec<u32>; 4] = Default::default();
        let mut stats = StepStats::default();
        for (i, d) in self.dirty.iter_mut().enumerate() {
            d.cur = [
                d.nx0.swap(i32::MAX, Relaxed),
                d.ny0.swap(i32::MAX, Relaxed),
                d.nx1.swap(i32::MIN, Relaxed),
                d.ny1.swap(i32::MIN, Relaxed),
            ];
            if d.cur[0] <= d.cur[2] && d.cur[1] <= d.cur[3] {
                let (cx, cy) = (i as i32 % self.cw, i as i32 / self.cw);
                phases[((cx & 1) + ((cy & 1) << 1)) as usize].push(i as u32);
                stats.active_chunks += 1;
                stats.visited_cells +=
                    ((d.cur[2] - d.cur[0] + 1) * (d.cur[3] - d.cur[1] + 1)) as u64;
            }
        }
        let s = self.shared();
        let mats = &self.mats;
        let tick = self.tick as u32;
        let seed = self.seed;
        let run = |i: u32| {
            let d = unsafe { &*s.dirty.add(i as usize) };
            let [x0, y0, x1, y1] = d.cur;
            let mut ctx = Ctx {
                s,
                mats,
                parity,
                rng: (i.wrapping_mul(0x9E37_79B9) ^ tick.wrapping_mul(0x85EB_CA6B) ^ seed) | 1,
            };
            ctx.rand();
            // From the bottom up, so what falls makes room for what is above it; the direction along a row
            // alternates so nothing drifts to one side.
            let mut y = y1;
            while y >= y0 {
                if (y as u32 ^ tick) & 1 == 0 {
                    for x in x0..=x1 {
                        unsafe { ctx.update(x, y) };
                    }
                } else {
                    for x in (x0..=x1).rev() {
                        unsafe { ctx.update(x, y) };
                    }
                }
                y -= 1;
            }
        };
        // The order of the four colours turns with the tick.
        for k in 0..4 {
            let phase = &phases[(k + self.tick as usize) & 3];
            match &self.pool {
                Some(pool) if phase.len() > 1 => {
                    pool.install(|| phase.par_iter().for_each(|&i| run(i)));
                }
                _ => phase.iter().for_each(|&i| run(i)),
            }
        }
        self.stats = stats;
        self.tick += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mats() -> (DenseMaterials, [u8; 8]) {
        let mut m = DenseMaterials::new();
        let rock = m.add(DMat::new("rock", Kind::Solid));
        let sand = m.add(DMat::new("sand", Kind::Powder).density(150));
        let water = m.add(DMat::new("water", Kind::Liquid).density(100).tag(TAG_WET));
        let oil = m.add(DMat::new("oil", Kind::Liquid).density(80).burns(200, 40, 0));
        let smoke = m.add(DMat::new("smoke", Kind::Gas).lives(20, 60, 60, 0));
        let fire = m.add(DMat::new("fire", Kind::Fire).lives(4, 12, 200, 0).tag(TAG_HOT));
        let wood = m.add(DMat::new("wood", Kind::Solid).burns(60, 60, 0));
        let steam = m.add(DMat::new("steam", Kind::Gas).lives(40, 90, 40, water));
        m.get_mut(water).boil_into = steam;
        m.react(water, fire, steam, 0, 12);
        (m, [rock, sand, water, oil, smoke, fire, wood, steam])
    }

    fn boxed(w: usize, h: usize, threads: usize) -> (DenseWorld, [u8; 8]) {
        let (m, ids) = mats();
        let mut world = DenseWorld::new(w, h, m, threads);
        let (w, h) = (world.width(), world.height());
        world.fill_rect(0, h - 4, w, 4, ids[0]);
        world.fill_rect(0, 0, 2, h, ids[0]);
        world.fill_rect(w - 2, 0, 2, h, ids[0]);
        (world, ids)
    }

    #[test]
    fn sand_falls_and_piles_and_the_world_goes_to_sleep() {
        let (mut world, ids) = boxed(256, 128, 1);
        world.fill_rect(100, 10, 20, 20, ids[1]);
        for _ in 0..400 {
            world.step();
        }
        assert_eq!(world.count(0, 0, 256, 128, ids[1]), 400, "no grain is lost");
        assert_eq!(world.count(0, 0, 256, 60, ids[1]), 0, "it all fell");
        assert_eq!(world.stats.active_chunks, 0, "at rest, nothing is simulated");
    }

    #[test]
    fn water_levels_out_and_sand_sinks_in_it() {
        let (mut world, ids) = boxed(256, 128, 1);
        world.fill_rect(20, 60, 40, 40, ids[2]);
        world.fill_rect(30, 20, 6, 6, ids[1]);
        for _ in 0..1500 {
            world.step();
        }
        assert_eq!(world.count(0, 0, 256, 128, ids[2]), 1600, "no water is lost");
        // 1600 cells over 252 columns: at most 8 rows deep everywhere.
        assert_eq!(world.count(0, 0, 256, 124 - 9, ids[2]), 0, "the water lies flat");
        assert_eq!(world.count(0, 114, 256, 10, ids[1]), 36, "the sand is at the bottom");
    }

    #[test]
    fn oil_floats_on_water_and_burns_away() {
        let (mut world, ids) = boxed(128, 128, 1);
        world.fill_rect(2, 100, 124, 24, ids[2]);
        world.fill_rect(40, 80, 30, 10, ids[3]);
        for _ in 0..600 {
            world.step();
        }
        assert_eq!(world.count(0, 104, 128, 20, ids[3]), 0, "oil stays on top");
        let oil = world.count(0, 0, 128, 128, ids[3]);
        assert_eq!(oil, 300);
        for x in 50..60 {
            world.put(x, 96, ids[5]);
        }
        for _ in 0..3000 {
            world.step();
        }
        assert!(
            world.count(0, 0, 128, 128, ids[3]) < 30,
            "the oil burned: {} left",
            world.count(0, 0, 128, 128, ids[3])
        );
    }

    #[test]
    fn wood_burns_and_water_puts_it_out() {
        let (mut world, ids) = boxed(128, 128, 1);
        world.fill_rect(30, 100, 40, 6, ids[6]);
        assert!(world.ignite(31, 100));
        for _ in 0..4000 {
            world.step();
        }
        assert_eq!(world.count(0, 0, 128, 128, ids[6]), 0, "the wood is gone");

        // A plank lit at one end, and water poured over it at once.
        let (mut world, ids) = boxed(128, 128, 1);
        world.fill_rect(30, 123, 60, 1, ids[6]);
        world.ignite(31, 123);
        world.fill_rect(20, 90, 80, 20, ids[2]);
        for _ in 0..4000 {
            world.step();
        }
        assert!(
            world.count(0, 0, 128, 128, ids[6]) > 40,
            "the water saved most of it: {} left",
            world.count(0, 0, 128, 128, ids[6])
        );
    }

    #[test]
    fn threads_do_not_lose_or_duplicate_cells() {
        let (mut world, ids) = boxed(512, 256, 0);
        for i in 0..12 {
            world.fill_rect(20 + i * 40, 20 + (i % 3) * 30, 24, 24, ids[1 + (i % 2) as usize]);
        }
        let (sand, water) = (
            world.count(0, 0, 512, 256, ids[1]),
            world.count(0, 0, 512, 256, ids[2]),
        );
        for _ in 0..600 {
            world.step();
        }
        assert_eq!(world.count(0, 0, 512, 256, ids[1]), sand);
        assert_eq!(world.count(0, 0, 512, 256, ids[2]), water);
    }
}
