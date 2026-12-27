//! The player (scene playlist + theme + options) and the interactive loop.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::color::{Color, ColorMode};
use crate::config::{self, Background, Config, Override};
use crate::eggs::{self, Eggs};
use crate::fiesta::{Fiesta, Overlay, Setting};
use crate::render::{BOLD, Canvas, DIM, Renderer};
use crate::scene::{Ctx, Opts, Scene, SceneInfo};
use crate::scenes::{self, hollywood::one_line};
use crate::term::{self, Event, Key, Term};
use crate::theme::{self, TermColors, Theme};

/// Resolves a theme name: user themes first, then the dynamic and built-in ones.
pub fn resolve_theme(name: &str, cfg: &Config, tc: &TermColors) -> Result<Theme, String> {
    fn base(name: &str, tc: &TermColors) -> Result<Theme, String> {
        match name {
            "terminal" => Ok(Theme::terminal(tc)),
            "wal" | "pywal" => Theme::wal(),
            _ => Theme::builtin(name)
                .ok_or_else(|| format!("unknown theme '{name}' (see `oxiper list themes`)")),
        }
    }
    if let Some(t) = cfg.theme_table(name) {
        // `base` never looks at the user's themes, so `[themes.nord]` can
        // inherit the built-in nord it is named after.
        let inherit = t.get("inherit").and_then(|v| v.as_str());
        let parent = inherit.map(|p| base(p, tc)).transpose()?;
        return Theme::from_table(name, t, parent);
    }
    base(name, tc)
}

/// The theme a scene asks for in its own table (`theme = ""`, the default
/// the template shows, is none).
fn scene_theme(cfg: &Config, scene: &str) -> Option<String> {
    scene_str(cfg, scene, "theme").filter(|t| !t.is_empty())
}

/// The scenes whose own theme cannot be had. Any scene's, not only the
/// playlist's: the arrow keys reach them all.
fn scene_theme_problems(cfg: &Config, tc: &TermColors) -> Vec<String> {
    let problem = |info: &&SceneInfo| {
        let theme = scene_theme(cfg, info.name)?;
        let e = resolve_theme(&theme, cfg, tc).err()?;
        Some(format!("scenes.{}.theme: {e}", info.name))
    };
    scenes::ALL.iter().filter_map(problem).collect()
}

/// What `config check` has to say about the themes: the global one, the
/// user's own and each scene's.
pub fn theme_problems(cfg: &Config, tc: &TermColors) -> Vec<String> {
    let mut problems = Vec::new();
    if let Err(e) = resolve_theme(&cfg.theme, cfg, tc) {
        problems.push(e);
    }
    for n in cfg.custom_theme_names() {
        if let Err(e) = resolve_theme(&n, cfg, tc) {
            problems.push(e);
        }
    }
    problems.extend(scene_theme_problems(cfg, tc));
    problems
}

/// The hollywood preset's warnings, or why it cannot be used (spec 8.5, 8.6).
/// Checked whether or not hollywood is in the playlist: the arrow keys reach it.
pub fn preset_problems(cfg: &Config) -> Result<Vec<String>, String> {
    scenes::hollywood::preset_check(&cfg.scene_table("hollywood"))
}

/// What `config check` has to say: about `cfg`, and about what the screensaver
/// makes of it, with its `[saver]` section laid over the rest.
pub fn config_problems(cfg: &Config, saver: Result<Config, String>) -> Vec<String> {
    let of = |cfg: &Config| {
        let mut problems = cfg.warnings.clone();
        problems.extend(theme_problems(cfg, &TermColors::default()));
        match preset_problems(cfg) {
            Ok(warnings) => problems.extend(warnings),
            Err(e) => problems.push(e),
        }
        problems
    };
    let mut problems = of(cfg);
    let of_saver = match saver {
        Ok(cfg) => of(&cfg),
        Err(e) => vec![e],
    };
    for p in of_saver {
        // Said already, of the whole config or of `saver.<key>` by name.
        let named = p.replace("unknown setting '", "unknown setting 'saver.");
        if !problems.contains(&p) && !problems.contains(&named) {
            problems.push(format!("[saver] {p}"));
        }
    }
    problems
}

/// Does this config need the terminal's 16-color palette?
pub fn wants_palette(cfg: &Config) -> bool {
    let uses = |n: &str| {
        n == "terminal"
            || cfg
                .theme_table(n)
                .and_then(|t| t.get("inherit"))
                .and_then(|v| v.as_str())
                == Some("terminal")
    };
    uses(&cfg.theme)
        || cfg.scenes.iter().any(|s| {
            cfg.scene_table(s.name)
                .get("theme")
                .and_then(|v| v.as_str())
                .is_some_and(uses)
        })
}

fn scene_str(cfg: &Config, scene: &str, key: &str) -> Option<String> {
    cfg.scene_table(scene)
        .get(key)
        .and_then(|v| v.as_str())
        .map(String::from)
}

fn scene_num(cfg: &Config, scene: &str, key: &str) -> Option<f64> {
    match cfg.scene_table(scene).get(key)? {
        toml::Value::Float(f) => Some(*f),
        toml::Value::Integer(i) => Some(*i as f64),
        _ => None,
    }
}

/// The holiday on the set: only a forced one.
pub fn set_day(s: Setting) -> Fiesta {
    match s {
        Setting::Fixed(f) => f,
        Setting::Auto | Setting::Off => Fiesta::NONE,
    }
}

pub struct Player {
    pub cfg: Config,
    pub theme: Theme,
    pub tc: TermColors,
    pub bg: Color,
    order: Vec<usize>,
    pos: usize,
    pub info: &'static SceneInfo,
    opts: Opts,
    scene: Box<dyn Scene>,
    seed: u64,
    rng: fastrand::Rng,
    pub w: u16,
    pub h: u16,
    /// Seconds the current scene has been on screen (unscaled, pauses excluded).
    pub elapsed: f64,
    /// A theme picked interactively; wins over per-scene and global themes.
    forced_theme: Option<String>,
    /// The easter egg now playing, if any (see `crate::eggs`).
    eggs: Eggs,
    /// The holiday on (see `crate::fiesta`), what it puts over every scene,
    /// and real seconds since the date was last looked at.
    fiesta: Fiesta,
    overlay: Overlay,
    fiesta_age: f64,
    /// On a film set: `cfg.set_mode` at start, then the `s` key's, until a
    /// reload changes `set_mode` itself.
    set: bool,
    /// May the eggs play? Set when set mode goes on (to `cfg.set_eggs`) or
    /// off (to on), at start-up too; flipped by the `e` key; set again by a
    /// reload only when `set_eggs` changed in it.
    eggs_on: bool,
    /// The number that, as `seed =`, leads to `seed`: the config's at
    /// start-up, one drawn on the set, None once `r` or an arrow has drawn
    /// a seed off it.
    seed_no: Option<u64>,
    /// The preset file that refused the last reload, which `poll_config`
    /// watches besides config.toml (spec 8.6).
    waiting: Option<scenes::hollywood::Waiting>,
}

/// Real seconds between looks at the date, so a holiday starts at midnight.
const FIESTA_CHECK: f64 = 60.0;

/// The numbers drawn on the set run from 1 to this (spec 9.4).
const SEED_NOS: u64 = 9999;

/// Seconds the HUD shows a number drawn on the set.
const SEED_SECS: f32 = 4.0;

/// About the longest step, in real seconds, a scene is given at once.
const STEP: f64 = 0.1;

impl Player {
    pub fn new(cfg: Config, tc: TermColors, w: u16, h: u16) -> Result<Player, String> {
        // Validate the global theme even if the first scene brings its own,
        // and every scene's own, not only the first one's.
        let mut theme = resolve_theme(&cfg.theme, &cfg, &tc)?;
        if let Some(e) = scene_theme_problems(&cfg, &tc).into_iter().next() {
            return Err(e);
        }
        preset_problems(&cfg)?;
        // On the set without a `seed`, one is drawn, and the start is
        // exactly the one `seed = n` makes, playlist order included.
        let seed_no = cfg
            .seed
            .or_else(|| cfg.set_mode.then(|| fastrand::Rng::new().u64(1..=SEED_NOS)));
        let mut rng = seed_no.map_or_else(fastrand::Rng::new, fastrand::Rng::with_seed);
        let mut order: Vec<usize> = (0..cfg.scenes.len()).collect();
        if cfg.shuffle {
            rng.shuffle(&mut order);
        }
        let info = cfg.scenes[order[0]];
        if let Some(name) = scene_theme(&cfg, info.name) {
            theme = resolve_theme(&name, &cfg, &tc)?;
        }
        let seed = rng.u64(..);
        let set = cfg.set_mode;
        let eggs_on = !set || cfg.set_eggs;
        let opts = Opts::new(info.options, cfg.scene_table(info.name)).with_set_mode(set);
        let bg = Player::bg_for(&cfg, &theme, &tc);
        let fiesta = Player::day(&cfg, set);
        let ctx = Ctx {
            theme: &theme,
            opts: &opts,
            bg,
            seed,
            fiesta,
        };
        let scene = Player::make(info, &ctx, w, h);
        let mut eggs = Eggs::new(w, h);
        // Hung before the first frame, so the holiday is there from the start.
        let mut overlay = Overlay::new(w, h);
        overlay.update(0.0, fiesta);
        // A forced rate (for testing) plays an egg even in `snap` and `record`.
        if eggs_on && cfg.egg_rate >= eggs::FORCE_RATE {
            eggs.start(&cfg.eggs, fiesta);
        }
        Ok(Player {
            cfg,
            theme,
            tc,
            bg,
            order,
            pos: 0,
            info,
            opts,
            scene,
            seed,
            rng,
            w,
            h,
            elapsed: 0.0,
            forced_theme: None,
            eggs,
            fiesta,
            overlay,
            fiesta_age: 0.0,
            set,
            eggs_on,
            seed_no,
            waiting: None,
        })
    }

    /// The holiday on today: the calendar's, or on the set only a forced one.
    fn day(cfg: &Config, set: bool) -> Fiesta {
        if set {
            set_day(cfg.fiestas)
        } else {
            cfg.fiestas.resolve()
        }
    }

    /// The number that, as `seed =`, leads to the seed in use; None when there is none.
    pub fn seed_no(&self) -> Option<u64> {
        self.seed_no
    }

    /// The HUD's note after `r` or the arrows on the set: the scene and its number.
    fn seed_note(&self) -> Option<String> {
        let n = self.seed_no.filter(|_| self.set)?;
        Some(format!("{} · seed {n}", self.info.name))
    }

    /// The scene's next seed: on the set one that can be written down,
    /// elsewhere the generator's next number, as it always was.
    fn next_seed(&mut self) {
        if self.set {
            self.draw_number();
        } else {
            self.seed = self.rng.u64(..);
            self.seed_no = None;
        }
    }

    /// Draws a number from 1 to 9999 and does with it what `new` does with
    /// `seed = n`: a generator started from it, the playlist's shuffle
    /// (drawn and thrown away: the order in use stays), the scene's seed.
    /// That generator is the player's from here on (spec 9.4).
    fn draw_number(&mut self) {
        let n = self.rng.u64(1..=SEED_NOS);
        let mut rng = fastrand::Rng::with_seed(n);
        if self.cfg.shuffle {
            let mut order: Vec<usize> = (0..self.cfg.scenes.len()).collect();
            rng.shuffle(&mut order);
        }
        self.seed = rng.u64(..);
        self.rng = rng;
        self.seed_no = Some(n);
    }

    /// Does the playlist move on by itself?
    pub fn cycles(&self) -> bool {
        !self.set && self.duration() > 0.0 && self.cfg.scenes.len() > 1
    }

    /// Flips set mode and rebuilds the scene; the HUD's note. Going on
    /// with a seed no number leads to, it draws one; going on, the note
    /// says the number. The eggs are set again (to `set_eggs` going on, on
    /// going off), and when that flips them the note says so.
    pub fn toggle_set(&mut self) -> String {
        self.set = !self.set;
        if self.set && self.seed_no.is_none() {
            self.draw_number();
        }
        let eggs_were = self.eggs_on;
        self.switch_eggs(!self.set || self.cfg.set_eggs);
        let eggs = match (eggs_were, self.eggs_on) {
            (true, false) => " · eggs off",
            (false, true) => " · eggs on",
            _ => "",
        };
        self.fiesta = Player::day(&self.cfg, self.set);
        self.overlay.update(0.0, self.fiesta);
        self.rebuild();
        match self.seed_no {
            Some(n) if self.set => format!("set mode on · seed {n}{eggs}"),
            _ => format!("set mode off{eggs}"),
        }
    }

    /// Flips the eggs' switch; turning it off cuts the egg that is playing.
    /// The new state.
    pub fn toggle_eggs(&mut self) -> bool {
        self.switch_eggs(!self.eggs_on);
        self.eggs_on
    }

    /// Sets the eggs' switch; turning it off cuts the egg that is playing,
    /// turning it on starts none.
    fn switch_eggs(&mut self, on: bool) {
        if self.eggs_on && !on {
            self.eggs.stop();
        }
        self.eggs_on = on;
    }

    /// Seconds to show the current scene: its own `duration`, else the global one.
    pub fn duration(&self) -> f64 {
        scene_num(&self.cfg, self.info.name, "duration").unwrap_or(self.cfg.duration)
    }

    fn speed(&self) -> f32 {
        (self.cfg.speed * scene_num(&self.cfg, self.info.name, "pace").unwrap_or(1.0)) as f32
    }

    /// Switches to the theme the current scene wants, if it differs.
    fn apply_scene_theme(&mut self) {
        let want = self
            .forced_theme
            .clone()
            .or_else(|| scene_theme(&self.cfg, self.info.name))
            .unwrap_or_else(|| self.cfg.theme.clone());
        if want != self.theme.name
            && let Ok(t) = resolve_theme(&want, &self.cfg, &self.tc)
        {
            self.theme = t;
            self.bg = Player::bg_for(&self.cfg, &self.theme, &self.tc);
        }
    }

    /// The color fades should approach (see `Ctx::bg`).
    fn bg_for(cfg: &Config, theme: &Theme, tc: &TermColors) -> Color {
        match cfg.background {
            Background::Color(c) => return c,
            Background::Theme if theme.bg != Color::Reset => return theme.bg,
            _ => {}
        }
        cfg.bg_hint.or(tc.bg).unwrap_or(theme.bg)
    }

    /// The background painted into empty cells.
    pub fn canvas_bg(&self) -> Color {
        match self.cfg.background {
            Background::Transparent => Color::Reset,
            Background::Theme => self.theme.bg,
            Background::Color(c) => c,
        }
    }

    fn make(info: &SceneInfo, ctx: &Ctx, w: u16, h: u16) -> Box<dyn Scene> {
        let mut s = (info.make)(ctx);
        s.resize(ctx, w, h);
        s.retheme(ctx);
        s
    }

    fn rebuild(&mut self) {
        self.apply_scene_theme();
        self.opts = Opts::new(self.info.options, self.cfg.scene_table(self.info.name))
            .with_set_mode(self.set);
        let ctx = Ctx {
            theme: &self.theme,
            opts: &self.opts,
            bg: self.bg,
            seed: self.seed,
            fiesta: self.fiesta,
        };
        self.scene = Player::make(self.info, &ctx, self.w, self.h);
        self.elapsed = 0.0;
    }

    pub fn update(&mut self, dt: f32) {
        let ctx = Ctx {
            theme: &self.theme,
            opts: &self.opts,
            bg: self.bg,
            seed: self.seed,
            fiesta: self.fiesta,
        };
        // Scene time for motion, wall-clock time for the scene's clocks.
        self.scene.tick(&ctx, dt * self.speed(), dt);
        self.overlay.update(dt, self.fiesta);
        self.eggs.update(dt);
        if self.eggs_on && self.cfg.egg_rate >= eggs::FORCE_RATE {
            self.eggs.start(&self.cfg.eggs, self.fiesta);
        }
    }

    /// Plays `dt` real seconds in steps of `STEP` or so. A still scene lets
    /// the loop sleep for up to a second: its clocks and the playlist's get
    /// all of it.
    pub fn advance(&mut self, dt: f64) {
        let steps = (dt / STEP).round().max(1.0);
        for _ in 0..steps as u32 {
            self.update((dt / steps) as f32);
        }
        self.elapsed += dt;
    }

    /// Looks at the date now and then, after `dt` real seconds, so a
    /// holiday starts at midnight even while a still scene sleeps (the
    /// interactive loop only: `snap`, `record` and `bench` stay reproducible).
    pub fn watch_calendar(&mut self, dt: f64) {
        self.fiesta_age += dt;
        if self.fiesta_age >= FIESTA_CHECK {
            self.fiesta_age = 0.0;
            self.set_fiesta(Player::day(&self.cfg, self.set));
        }
    }

    /// Dresses the scene for a holiday (or for none) if it changed.
    fn set_fiesta(&mut self, fiesta: Fiesta) {
        if fiesta == self.fiesta {
            return;
        }
        self.fiesta = fiesta;
        self.overlay.update(0.0, fiesta);
        let ctx = Ctx {
            theme: &self.theme,
            opts: &self.opts,
            bg: self.bg,
            seed: self.seed,
            fiesta: self.fiesta,
        };
        self.scene.retheme(&ctx);
    }

    /// Lets the scene look at the files it reads besides its options (the
    /// interactive loop only, once a second: `snap`, `record` and `bench`
    /// stay reproducible). `Some`: a note or a reason for the HUD.
    pub fn refresh(&mut self) -> Option<Result<String, String>> {
        let ctx = Ctx {
            theme: &self.theme,
            opts: &self.opts,
            bg: self.bg,
            seed: self.seed,
            fiesta: self.fiesta,
        };
        self.scene.refresh(&ctx)
    }

    /// Rolls for an easter egg after `dt` real seconds (the interactive loop
    /// only: `snap`, `record` and `bench` stay reproducible). With the eggs
    /// off the clock still runs, but nothing is rolled.
    pub fn roll_egg(&mut self, dt: f64, allow: bool) {
        let allow = allow && self.eggs_on;
        self.eggs
            .roll(&self.cfg.eggs, self.cfg.egg_rate, dt, allow, self.fiesta);
    }

    /// Plays an egg now (the hidden `E` key). False: the eggs are off.
    pub fn start_egg(&mut self) -> bool {
        if self.eggs_on {
            self.eggs.start(&self.cfg.eggs, self.fiesta);
        }
        self.eggs_on
    }

    pub fn draw(&mut self, c: &mut Canvas) {
        let ctx = Ctx {
            theme: &self.theme,
            opts: &self.opts,
            bg: self.bg,
            seed: self.seed,
            fiesta: self.fiesta,
        };
        self.scene.draw(&ctx, c);
        self.overlay.draw(c, &self.theme, self.fiesta);
        self.eggs.draw(c, &self.theme);
    }

    /// A whole frame on `c`, over the background of the theme now in use.
    pub fn frame(&mut self, c: &mut Canvas) {
        c.set_background(self.canvas_bg());
        c.clear();
        self.draw(c);
    }

    /// Real seconds until the scene's picture changes (see `Scene::next_change`).
    pub fn next_change(&self) -> f64 {
        if self.eggs.active() || self.fiesta.on() {
            return 0.0;
        }
        let speed = self.speed() as f64;
        (self.scene.next_change() as f64 / speed.max(1e-6)).max(0.0)
    }

    pub fn resize(&mut self, w: u16, h: u16) {
        self.w = w;
        self.h = h;
        self.eggs.resize(w, h);
        self.overlay.resize(w, h);
        let ctx = Ctx {
            theme: &self.theme,
            opts: &self.opts,
            bg: self.bg,
            seed: self.seed,
            fiesta: self.fiesta,
        };
        self.scene.resize(&ctx, w, h);
    }

    /// Moves through the playlist (or through every scene when only one is selected).
    pub fn step_scene(&mut self, dir: i32) {
        if self.order.len() > 1 {
            let n = self.order.len() as i32;
            let next = (self.pos as i32 + dir).rem_euclid(n) as usize;
            if self.cfg.shuffle && dir > 0 && next == 0 {
                let current = self.order[self.pos];
                self.rng.shuffle(&mut self.order);
                if self.order[0] == current {
                    self.order.rotate_left(1);
                }
            }
            self.pos = next;
            self.info = self.cfg.scenes[self.order[self.pos]];
        } else {
            let all = scenes::ALL;
            let i = all
                .iter()
                .position(|s| s.name == self.info.name)
                .unwrap_or(0) as i32;
            self.info = all[(i + dir).rem_euclid(all.len() as i32) as usize];
        }
        self.next_seed();
        self.rebuild();
    }

    pub fn reseed(&mut self) {
        self.next_seed();
        self.rebuild();
    }

    pub fn theme_names(&self) -> Vec<String> {
        let mut v: Vec<String> = theme::names()
            .into_iter()
            .filter(|n| *n != "wal" || Theme::wal().is_ok())
            .map(String::from)
            .collect();
        v.extend(self.cfg.custom_theme_names());
        v
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.bg = Player::bg_for(&self.cfg, &self.theme, &self.tc);
        let ctx = Ctx {
            theme: &self.theme,
            opts: &self.opts,
            bg: self.bg,
            seed: self.seed,
            fiesta: self.fiesta,
        };
        self.scene.retheme(&ctx);
    }

    pub fn step_theme(&mut self, dir: i32) {
        let names = self.theme_names();
        let i = names
            .iter()
            .position(|n| *n == self.theme.name)
            .unwrap_or(0) as i32;
        let n = names.len() as i32;
        for k in 1..n {
            let name = &names[(i + dir * k).rem_euclid(n) as usize];
            if let Ok(t) = resolve_theme(name, &self.cfg, &self.tc) {
                self.forced_theme = Some(name.clone());
                self.set_theme(t);
                return;
            }
        }
    }

    /// Applies a reloaded config, keeping as much running state as possible.
    pub fn reload(&mut self, cfg: Config) -> Result<(), String> {
        self.waiting = None;
        let theme = resolve_theme(&cfg.theme, &cfg, &self.tc)?;
        if let Some(e) = scene_theme_problems(&cfg, &self.tc).into_iter().next() {
            return Err(e);
        }
        // For the HUD: the reason first, on one line. Refused for its file,
        // it is tried again when the file changes.
        if let Err((why, waiting)) =
            scenes::hollywood::preset_refusal(&cfg.scene_table("hollywood"))
        {
            self.waiting = waiting;
            return Err(why);
        }
        let same_list = cfg.scenes.iter().map(|s| s.name).eq(self
            .cfg
            .scenes
            .iter()
            .map(|s| s.name));
        let same_opts = cfg.scene_table(self.info.name) == self.cfg.scene_table(self.info.name);
        let same_bg = cfg.background == self.cfg.background;
        // The last word wins: the key's choice stands until `set_mode` itself changes.
        let was_set = self.set;
        if cfg.set_mode != self.cfg.set_mode {
            self.set = cfg.set_mode;
        }
        let same_set = self.set == was_set;
        // The eggs' switch likewise: set again when set mode goes on or off,
        // or on the set when `set_eggs` changed.
        if !same_set || (self.set && cfg.set_eggs != self.cfg.set_eggs) {
            self.switch_eggs(!self.set || cfg.set_eggs);
        }
        // The number, as `seed =`, shuffles the playlist before the scene's
        // seed is drawn: with another shuffle it leads somewhere else.
        let reshuffle = cfg.shuffle != self.cfg.shuffle;
        let stale = reshuffle || (cfg.shuffle && cfg.scenes.len() != self.cfg.scenes.len());
        self.cfg = cfg;
        // Re-dressed below, with the theme.
        self.fiesta = Player::day(&self.cfg, self.set);
        self.overlay.update(0.0, self.fiesta);
        if !same_list {
            self.order = (0..self.cfg.scenes.len()).collect();
            if self.cfg.shuffle {
                self.rng.shuffle(&mut self.order);
            }
            self.pos = 0;
            self.info = self.cfg.scenes[self.order[0]];
        } else if reshuffle && self.order.len() > 1 {
            // The same playlist in its new order, from the scene on screen.
            let current = self.order[self.pos];
            self.order = (0..self.cfg.scenes.len()).collect();
            if self.cfg.shuffle {
                self.rng.shuffle(&mut self.order);
            }
            self.pos = self.order.iter().position(|&i| i == current).unwrap_or(0);
        }
        if stale {
            self.seed_no = None;
        }
        // Set mode turned on by the config, as by `s`, or the number gone
        // stale on the set: a number to write down, and the scene it gives.
        let drawn = self.set && self.seed_no.is_none() && (!same_set || stale);
        if drawn {
            self.draw_number();
        }
        self.forced_theme = None;
        self.set_theme(theme);
        if !same_list || !same_opts || !same_bg || !same_set || drawn {
            self.rebuild();
        } else {
            self.apply_scene_theme();
            let ctx = Ctx {
                theme: &self.theme,
                opts: &self.opts,
                bg: self.bg,
                seed: self.seed,
                fiesta: self.fiesta,
            };
            self.scene.retheme(&ctx);
        }
        Ok(())
    }

    fn label(&self) -> String {
        format!("{} · {}", self.info.name, self.theme.name)
    }
}

struct Hud {
    text: String,
    until: Instant,
    help: bool,
    /// The number on the set the HUD shows, and until when: a reason that
    /// comes meanwhile goes after it on its line instead of hiding it.
    seed: Option<(String, Instant)>,
}

/// The longest HUD line.
const HUD_LINE: usize = 60;

/// Seconds the HUD shows a reason (a refused reload, a bad preset).
const REASON_SECS: f32 = 5.0;

impl Hud {
    fn new() -> Hud {
        Hud {
            text: String::new(),
            until: Instant::now(),
            help: false,
            seed: None,
        }
    }

    fn show(&mut self, text: String, secs: f32) {
        self.text = text;
        self.until = Instant::now() + Duration::from_secs_f32(secs);
        self.seed = None;
    }

    /// A note that says a number on the set (`hollywood · seed 4821`), for
    /// `SEED_SECS`.
    fn show_seed(&mut self, note: String) {
        self.show(note.clone(), SEED_SECS);
        self.seed = Some((note, self.until));
    }

    /// A reason, for `REASON_SECS`; while a number is up, after it on the
    /// same line, cut to fit, so the number stays readable.
    fn show_reason(&mut self, why: String) {
        let seed = self
            .seed
            .take()
            .filter(|(_, until)| Instant::now() < *until);
        match &seed {
            Some((note, _)) => self.show(joined(note, &why), REASON_SECS),
            None => self.show(why, REASON_SECS),
        }
        self.seed = seed;
    }

    fn draw(&self, c: &mut Canvas, theme: &Theme) {
        let fg = if theme.fg == Color::Reset {
            Color::Reset
        } else {
            theme.fg
        };
        let accent = theme.pick(0, Color::Ansi(6));
        if Instant::now() < self.until && !self.text.is_empty() {
            let len = self.text.chars().count() as i32;
            let (x, y) = (c.w() as i32 - len - 2, c.h() as i32 - 1);
            c.text_attr(x - 1, y, " ", fg, 0);
            c.text_attr(x, y, &self.text, fg, BOLD);
            c.text_attr(x + len, y, " ", fg, 0);
        }
        if self.help {
            const LINES: &[(&str, &str)] = &[
                ("← →", "change scene"),
                ("↑ ↓", "change theme"),
                ("space", "pause"),
                ("+ -", "speed"),
                ("0", "reset speed"),
                ("r", "reseed scene"),
                ("s", "set mode"),
                ("e", "eggs on/off"),
                ("?", "close help"),
                ("q", "quit"),
            ];
            let (bw, bh) = (30, LINES.len() as i32 + 4);
            let x0 = (c.w() as i32 - bw) / 2;
            let y0 = (c.h() as i32 - bh) / 2;
            for y in 0..bh {
                for x in 0..bw {
                    let ch = match (x, y) {
                        (0, 0) => '╭',
                        (x, 0) if x == bw - 1 => '╮',
                        (0, y) if y == bh - 1 => '╰',
                        (x, y) if x == bw - 1 && y == bh - 1 => '╯',
                        (_, 0) => '─',
                        (_, y) if y == bh - 1 => '─',
                        (0, _) => '│',
                        (x, _) if x == bw - 1 => '│',
                        _ => ' ',
                    };
                    c.set_attr(x0 + x, y0 + y, ch, accent, if ch == ' ' { 0 } else { DIM });
                }
            }
            c.text_attr(x0 + 2, y0, " oxiper ", accent, BOLD);
            for (i, (k, v)) in LINES.iter().enumerate() {
                let y = y0 + 2 + i as i32;
                c.text_attr(x0 + 3, y, k, accent, BOLD);
                c.text(x0 + 11, y, v, fg);
            }
        }
    }
}

/// `note · why` on one HUD line: a longer one ends in `…`.
fn joined(note: &str, why: &str) -> String {
    let line = format!("{note} · {why}");
    if line.chars().count() <= HUD_LINE {
        return line;
    }
    let mut cut: String = line.chars().take(HUD_LINE - 1).collect();
    cut.push('…');
    cut
}

pub struct RunOpts {
    pub config_path: Option<PathBuf>,
    pub overrides: Vec<Override>,
    pub saver: bool,
}

/// What a reload of `config.toml` changed that the loop has to act on.
pub struct Reloaded {
    pub bg_changed: bool,
    pub mode: ColorMode,
    /// The entries dropped from the hollywood preset the reload named anew
    /// (0 when it named none, or the one in use).
    pub preset_warnings: usize,
}

impl Reloaded {
    /// The HUD's note: `config reloaded`, with the new preset's warnings.
    pub fn note(&self) -> String {
        match self.preset_warnings {
            0 => "config reloaded".into(),
            1 => "config reloaded · preset: 1 warning".into(),
            n => format!("config reloaded · preset: {n} warnings"),
        }
    }
}

/// Why config.toml was refused, for the HUD: one line, the reason first (the
/// path, the source a TOML error quotes or the list of every scene would push
/// it off the screen).
fn brief(path: Option<&Path>, e: String) -> String {
    if let Some(why) = path.and_then(config::syntax_error) {
        return one_line(format!("config: {why}"));
    }
    let bare = path.and_then(|p| e.strip_prefix(&format!("{}: ", p.display())));
    one_line(match bare {
        Some(why) => format!("config: {why}"),
        None => e,
    })
}

/// The real seconds a frame plays when `gap` have passed since the last one:
/// all that the loop meant to sleep, but not a stall (a suspend, a terminal
/// that stopped reading).
fn played(gap: f64, slept: f64) -> f64 {
    gap.min(slept + STEP)
}

/// What the `-` key makes of the speed: it stops at 0.05, and never speeds up
/// what the config set slower than that.
fn slower(speed: f64) -> f64 {
    (speed / 1.25).max(speed.min(0.05))
}

/// The once-a-second look at config.toml. None: unchanged. A refusal records
/// the file's mtime, so it is not tried again until the file changes (K9),
/// or, refused for the preset it names, until that file changes: a new
/// failed save is said once, and a good one lets the reload through.
fn poll_config(player: &mut Player, ro: &RunOpts) -> Option<Result<Reloaded, String>> {
    let preset_changed = player
        .waiting
        .as_ref()
        .is_some_and(scenes::hollywood::Waiting::changed);
    if !player.cfg.changed_on_disk() && !preset_changed {
        return None;
    }
    let refused = match Config::load(ro.config_path.as_deref(), &ro.overrides, ro.saver) {
        Ok(cfg) => {
            let bg_changed =
                cfg.background != player.cfg.background || cfg.strict != player.cfg.strict;
            let mode = cfg.color.unwrap_or_else(ColorMode::detect);
            let hollywood = cfg.scene_table("hollywood");
            let named =
                hollywood.get("preset") != player.cfg.scene_table("hollywood").get("preset");
            match player.reload(cfg) {
                Ok(()) => {
                    let preset_warnings = if named {
                        scenes::hollywood::preset_warnings(&hollywood)
                    } else {
                        0
                    };
                    return Some(Ok(Reloaded {
                        bg_changed,
                        mode,
                        preset_warnings,
                    }));
                }
                Err(e) => one_line(e),
            }
        }
        Err(e) => {
            player.waiting = None;
            brief(player.cfg.path.as_deref(), e)
        }
    };
    // Keep the old config but remember the mtime so we don't retry every second.
    player.cfg.mtime = player
        .cfg
        .path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    Some(Err(refused))
}

pub fn run(cfg: Config, ro: RunOpts) -> Result<(), String> {
    term::install_handlers();
    let setup = |e: std::io::Error| format!("cannot set up the terminal: {e}");
    let mut term = Term::open().map_err(setup)?;
    term.enter(ro.saver && cfg.exit_on_mouse).map_err(setup)?;
    let tc = term.query_colors(wants_palette(&cfg));
    let mode = cfg.color.unwrap_or_else(ColorMode::detect);
    let (w, h) = term.size();
    let mut player = Player::new(cfg, tc, w, h)?;
    let mut canvas = Canvas::new(w, h, player.canvas_bg());
    canvas.strict = player.cfg.strict;
    let mut renderer = Renderer::new(mode);
    let mut hud = Hud::new();
    if player.cfg.hud
        && !ro.saver
        && player.set
        && let Some(n) = player.seed_no()
    {
        hud.show_seed(format!("set mode · seed {n}"));
    }
    let mut events = Vec::with_capacity(16);
    let started = Instant::now();
    let mut last = Instant::now();
    let mut last_check = Instant::now();
    let mut paused = false;
    let mut focused = true;
    let mut dirty = true;
    // Seconds the loop meant to sleep since the last frame.
    let mut slept = 0.0;
    // Is the HUD on the screen?
    let mut hud_drawn = false;
    let quit = || term::QUIT.store(true, Ordering::SeqCst);

    while !term::QUIT.load(Ordering::SeqCst) {
        let frame_start = Instant::now();
        let real_dt = (frame_start - last).as_secs_f64();
        last = frame_start;
        let fps = if focused {
            player.cfg.fps
        } else {
            player.cfg.unfocused_fps
        };
        let running = !paused && fps > 0;

        if running {
            player.advance(played(real_dt, slept));
            player.roll_egg(real_dt, !hud.help);
            player.watch_calendar(real_dt);
            dirty = true;
            if player.cycles() && player.elapsed >= player.duration() {
                player.step_scene(1);
                if player.cfg.hud && !ro.saver {
                    hud.show(player.label(), 2.0);
                }
            }
        }
        let hud_visible = Instant::now() < hud.until || hud.help;
        // Once more after it goes: nothing else redraws a paused scene.
        if dirty || hud_visible || hud_drawn {
            player.frame(&mut canvas);
            hud.draw(&mut canvas, &player.theme);
            let bytes = renderer.frame(&canvas);
            if !bytes.is_empty() && term.out.write_all(bytes).is_err() {
                break;
            }
            dirty = false;
            hud_drawn = hud_visible;
        }

        if last_check.elapsed() >= Duration::from_secs(1) {
            last_check = Instant::now();
            if let Some(polled) = poll_config(&mut player, &ro) {
                match polled {
                    Ok(r) => {
                        if r.bg_changed || r.mode != renderer.mode {
                            renderer.mode = r.mode;
                            canvas.strict = player.cfg.strict;
                            renderer.invalidate();
                        }
                        let secs = if r.preset_warnings > 0 { 2.0 } else { 1.5 };
                        hud.show(r.note(), secs);
                    }
                    Err(e) => hud.show_reason(e),
                }
                dirty = true;
            }
            // The scene's own file (hollywood's preset), paused or not.
            if let Some(refreshed) = player.refresh() {
                match refreshed {
                    Ok(note) => hud.show(note, 2.0),
                    Err(why) => hud.show_reason(why),
                }
                dirty = true;
            }
        }

        // Sleep until the next frame, or longer when the scene says nothing will
        // change before then; input and signals wake us early either way.
        let deadline = if running {
            let mut wait = (1.0 / fps as f64).max(player.next_change().min(1.0));
            if player.cycles() {
                wait = wait.min((player.duration() - player.elapsed).max(0.0) + 0.001);
            }
            if hud_visible {
                wait = wait.min(0.25);
            }
            slept = wait;
            frame_start + Duration::from_secs_f64(wait)
        } else {
            slept = 0.0;
            Instant::now() + Duration::from_millis(250)
        };
        // What a key or a reload changed waits for the next frame, no longer.
        let next = frame_start + Duration::from_secs_f64(1.0 / player.cfg.fps as f64);
        loop {
            let until = if dirty { deadline.min(next) } else { deadline };
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || term::QUIT.load(Ordering::SeqCst) {
                break;
            }
            events.clear();
            term.poll(left, &mut events);
            // Ignore keys that arrive right at start-up (the keystroke that
            // launched us, auto-repeat).
            let settled = started.elapsed() > Duration::from_millis(300);
            for &ev in &events {
                match ev {
                    Event::Hangup => quit(),
                    Event::Resize => {
                        let (w, h) = term.size();
                        canvas.resize(w, h);
                        renderer.invalidate();
                        player.resize(w, h);
                        dirty = true;
                    }
                    Event::FocusOut => focused = false,
                    Event::FocusIn => {
                        focused = true;
                        last = Instant::now();
                    }
                    Event::MouseDown if ro.saver && settled => quit(),
                    Event::Key(_) if ro.saver && settled => quit(),
                    Event::Key(k) if settled && !ro.saver => {
                        match k {
                            Key::CtrlC | Key::CtrlD | Key::Esc | Key::Char('q') => quit(),
                            Key::Right | Key::Char('l' | 'n') => {
                                player.step_scene(1);
                                match player.seed_note() {
                                    Some(note) => hud.show_seed(note),
                                    None => hud.show(player.label(), 1.6),
                                }
                            }
                            Key::Left | Key::Char('h' | 'p') => {
                                player.step_scene(-1);
                                match player.seed_note() {
                                    Some(note) => hud.show_seed(note),
                                    None => hud.show(player.label(), 1.6),
                                }
                            }
                            Key::Up | Key::Char('k' | 't') => {
                                player.step_theme(1);
                                hud.show(player.label(), 1.6);
                            }
                            Key::Down | Key::Char('j' | 'T') => {
                                player.step_theme(-1);
                                hud.show(player.label(), 1.6);
                            }
                            Key::Char(' ') => {
                                paused = !paused;
                                hud.show(
                                    if paused {
                                        "paused".into()
                                    } else {
                                        player.label()
                                    },
                                    1.2,
                                );
                                last = Instant::now();
                            }
                            Key::Char('+' | '=') => {
                                player.cfg.speed = (player.cfg.speed * 1.25).min(50.0);
                                hud.show(format!("speed {:.2}×", player.cfg.speed), 1.2);
                            }
                            Key::Char('-' | '_') => {
                                player.cfg.speed = slower(player.cfg.speed);
                                hud.show(format!("speed {:.2}×", player.cfg.speed), 1.2);
                            }
                            Key::Char('0') => {
                                player.cfg.speed = 1.0;
                                hud.show("speed 1×".into(), 1.2);
                            }
                            Key::Char('r') => {
                                player.reseed();
                                match player.seed_note() {
                                    Some(note) => hud.show_seed(note),
                                    None => {
                                        hud.show(format!("{} · reseeded", player.info.name), 1.2)
                                    }
                                }
                            }
                            Key::Char('s') => {
                                let note = player.toggle_set();
                                // The number stays up as long as `r`'s.
                                if player.set {
                                    hud.show_seed(note);
                                } else {
                                    hud.show(note, 2.0);
                                }
                            }
                            Key::Char('?') => hud.help = !hud.help,
                            Key::Char('e') => {
                                let on = player.toggle_eggs();
                                hud.show(if on { "eggs on" } else { "eggs off" }.into(), 1.2);
                            }
                            Key::Char('E') if !hud.help => {
                                // Not a silent key: say why nothing came.
                                let on = player.start_egg();
                                if !on {
                                    hud.show("eggs off".into(), 1.2);
                                }
                            }
                            _ => {}
                        }
                        dirty = true;
                    }
                    _ => {}
                }
            }
        }
    }
    drop(term);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fiesta::Kind;

    /// The first day, the height and the last day of every holiday in a
    /// year, and the Navidad's own days.
    fn fiesta_days() -> Vec<Fiesta> {
        let mut days: Vec<Fiesta> = Vec::new();
        let mut add = |f: Fiesta| {
            if f.on() && !days.contains(&f) {
                days.push(f);
            }
        };
        for kind in Kind::ALL {
            add(Fiesta::height(kind));
            let mut seen: Vec<Fiesta> = Vec::new();
            for month in 1..=12 {
                let last = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month as usize - 1];
                for day in 1..=last {
                    let f = Fiesta::of_date(2027, month, day);
                    if f.is(kind) {
                        seen.push(f);
                    }
                }
            }
            if let (Some(&first), Some(&last)) = (seen.first(), seen.last()) {
                add(first);
                add(last);
            }
        }
        for (month, day) in [
            (12, 16),
            (12, 23),
            (12, 24),
            (12, 28),
            (12, 31),
            (1, 1),
            (1, 6),
        ] {
            add(Fiesta::of_date(2027, month, day));
        }
        days
    }

    /// `[themes.nord]` with `inherit = "nord"` is the built-in nord with
    /// the user's changes, not a theme built on nothing.
    #[test]
    fn a_theme_can_inherit_the_builtin_it_is_named_after() {
        let cfg = Config::from_toml("[themes.nord]\ninherit = 'nord'\nfg = '#ff0000'\n");
        let t = resolve_theme("nord", &cfg, &TermColors::default()).unwrap();
        let nord = Theme::builtin("nord").unwrap();
        assert_eq!(t.fg, Color::Rgb(255, 0, 0));
        assert_eq!((t.ramp, t.colors, t.bg), (nord.ramp, nord.colors, nord.bg));
    }

    fn player(toml: &str) -> Result<Player, String> {
        Player::new(Config::from_toml(toml), TermColors::default(), 80, 24)
    }

    /// A scene's own theme is checked like the global one, wherever the
    /// scene is in the playlist (it used to be an error for the first scene
    /// and silently ignored for the others).
    #[test]
    fn a_scenes_unknown_theme_is_an_error() {
        for order in ["fire,neo", "neo,fire", "neo"] {
            let toml =
                format!("scene = '{order}'\nfiestas = 'none'\n[scenes.fire]\ntheme = 'nope'\n");
            let Err(e) = player(&toml) else {
                panic!("{order}: started with an unknown theme");
            };
            assert!(e.contains("scenes.fire.theme") && e.contains("nope"), "{e}");
        }
        // A reload with one is refused, and the old config stays.
        let mut p = player("scene = 'neo,fire'\nfiestas = 'none'\n")
            .ok()
            .unwrap();
        let bad =
            Config::from_toml("scene = 'neo,fire'\nfps = 12\n[scenes.fire]\ntheme = 'nope'\n");
        assert!(p.reload(bad).is_err());
        assert_eq!(p.cfg.fps, 30);
        // `theme = ""`, the default the template shows, is no theme of its own.
        let p =
            player("scene = 'fire'\nfiestas = 'none'\ntheme = 'nord'\n[scenes.fire]\ntheme = ''\n");
        assert_eq!(p.ok().unwrap().theme.name, "nord");
    }

    /// `config check` reports a scene's unknown theme too.
    #[test]
    fn config_check_sees_scene_themes() {
        let tc = TermColors::default();
        let cfg =
            Config::from_toml("[scenes.fire]\ntheme = 'nope'\n[scenes.neo]\ntheme = 'nord'\n");
        let problems = theme_problems(&cfg, &tc);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("scenes.fire.theme"), "{problems:?}");
        assert!(theme_problems(&Config::from_toml("theme = 'nord'"), &tc).is_empty());
        assert_eq!(
            theme_problems(&Config::from_toml("theme = 'nope'"), &tc).len(),
            1
        );
    }

    /// A file of this test's own under the temporary directory, holding `text`.
    fn temp_file(name: &str, text: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("oxiper-app-{}-{name}.toml", std::process::id()));
        std::fs::write(&path, text).unwrap();
        path
    }

    /// `[scenes.hollywood]` naming the preset at `path`.
    fn naming(path: &std::path::Path) -> String {
        format!("[scenes.hollywood]\npreset = '{}'\n", path.display())
    }

    /// A preset that cannot be used and has never loaded stops oxiper before
    /// it starts, whether or not hollywood is in the playlist (spec 8.6).
    #[test]
    fn a_broken_preset_stops_the_start() {
        let broken = temp_file("start-broken", "tema = 'software libre'\ntitulos = [\n");
        let missing = std::env::temp_dir().join(format!(
            "oxiper-app-{}-start-missing.toml",
            std::process::id()
        ));
        for scene in ["hollywood", "neo"] {
            let head = format!("scene = '{scene}'\nfiestas = 'none'\n");
            let Err(e) = player(&format!("{head}{}", naming(&broken))) else {
                panic!("{scene}: started with a broken preset");
            };
            assert!(e.contains(&*broken.display().to_string()), "{e}");
            assert!(e.contains("line"), "{e}");
            let Err(e) = player(&format!("{head}{}", naming(&missing))) else {
                panic!("{scene}: started with a missing preset");
            };
            assert!(e.contains(&*missing.display().to_string()), "{e}");
            let Err(e) = player(&format!("{head}[scenes.hollywood]\npreset = 2026\n")) else {
                panic!("{scene}: started with a preset that is a number");
            };
            assert!(e.contains("quote"), "{e}");
        }
    }

    /// An empty file is a valid preset, the neutral base, when nothing
    /// loaded from it before.
    #[test]
    fn an_empty_preset_that_never_loaded_is_the_base() {
        let empty = temp_file("start-empty", "");
        let toml = format!("scene = 'hollywood'\nfiestas = 'none'\n{}", naming(&empty));
        assert!(player(&toml).is_ok());
    }

    /// `config check` reads the config as the screensaver does, too: a typo
    /// in `[saver]` is one only `--saver` trips over.
    #[test]
    fn config_check_sees_the_saver() {
        let check = |saver: &str| {
            let path = temp_file("check-saver", &format!("fps = 'x'\n[saver]\n{saver}\n"));
            let load = |saver| Config::load(Some(&path), &[], saver);
            config_problems(&load(false).unwrap(), load(true))
        };
        // What both runs trip over is said once.
        assert_eq!(check("theme = 'nord'").len(), 1);
        for (bad, want) in [
            ("scene = 'bonsay'", "[saver] unknown scene 'bonsay'"),
            ("theme = 'nope'", "[saver] unknown theme 'nope'"),
            ("duration = 'x'", "[saver] 'duration' should be a number"),
            ("idel = 3", "unknown setting 'saver.idel'"),
        ] {
            let problems = check(bad);
            assert_eq!(problems.len(), 2, "{problems:?}");
            let said = problems.iter().any(|p| p.starts_with(want));
            assert!(said, "{problems:?}");
        }
    }

    /// The bottom row of the player's next frame.
    fn bottom_row(p: &mut Player) -> String {
        let mut c = Canvas::new(p.w, p.h, Color::Reset);
        p.draw(&mut c);
        let w = p.w as usize;
        c.cells()[c.cells().len() - w..]
            .iter()
            .map(|cell| cell.ch)
            .collect()
    }

    /// A reload that names a preset that never loaded and is broken is
    /// refused: the scene, the config in use and the old preset stay
    /// (spec 11.4).
    #[test]
    fn a_reload_naming_a_broken_preset_is_refused() {
        let good = temp_file("reload-good", "titulares = ['Lo que se queda']\n");
        let broken = temp_file("reload-broken", "tema = \n");
        let mut p = player(&format!(
            "scene = 'hollywood,neo'\nfiestas = 'none'\n{}",
            naming(&good)
        ))
        .ok()
        .unwrap();
        assert!(bottom_row(&mut p).contains("LO QUE SE QUEDA"));
        // Which scene is on: the same one, not one built again.
        let on = |p: &Player| &*p.scene as *const dyn Scene as *const ();
        let scene = on(&p);
        let bad = Config::from_toml(&format!(
            "scene = 'hollywood,neo'\nfps = 12\n{}",
            naming(&broken)
        ));
        let Err(e) = p.reload(bad) else {
            panic!("a reload naming a broken preset was taken");
        };
        assert!(e.starts_with("preset: ") && e.chars().count() <= 60, "{e}");
        assert_eq!(p.cfg.fps, 30);
        assert_eq!(p.info.name, "hollywood");
        assert!(std::ptr::eq(on(&p), scene));
        p.update(5.0);
        assert!(bottom_row(&mut p).contains("LO QUE SE QUEDA"));
        assert_eq!(p.refresh(), None);
    }

    /// The interactive loop's once-a-second look reaches the scene: an edit of
    /// hollywood's preset is taken in; a scene with no file answers nothing.
    #[test]
    fn refresh_reaches_the_scene() {
        let path = temp_file("refresh", "titulares = ['Antes']\n");
        let mut p = player(&format!(
            "scene = 'hollywood'\nfiestas = 'none'\n{}",
            naming(&path)
        ))
        .ok()
        .unwrap();
        assert_eq!(p.refresh(), None);
        std::fs::write(&path, "titulares = ['Despues de editar']\n").unwrap();
        assert!(matches!(p.refresh(), Some(Ok(_))));
        assert!(bottom_row(&mut p).contains("DESPUES DE EDITAR"));
        assert_eq!(p.refresh(), None);
        let mut neo = player("scene = 'neo'\nfiestas = 'none'\n").ok().unwrap();
        assert_eq!(neo.refresh(), None);
    }

    /// `config check` lists a preset's warnings, each with the preset's
    /// name, and its error.
    #[test]
    fn config_check_sees_presets() {
        let one_bad = temp_file(
            "check-one-bad",
            "titulares = ['GNU no es Unix', 'Hola {n']\n",
        );
        let stem = one_bad.file_stem().unwrap().to_str().unwrap();
        let cfg = Config::from_toml(&naming(&one_bad));
        let problems = preset_problems(&cfg).unwrap();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with(&format!("{stem}: ")),
            "{problems:?}"
        );
        assert!(problems[0].contains("titulares["), "{problems:?}");
        let broken = temp_file("check-broken", "titulares = [\n");
        assert!(preset_problems(&Config::from_toml(&naming(&broken))).is_err());
        assert_eq!(preset_problems(&Config::from_toml("")), Ok(vec![]));
    }

    /// A reload that the `Player` refuses is not tried again until the file
    /// changes: two polls after one bad save make one error (K9).
    #[test]
    fn a_refused_reload_is_tried_once() {
        let path = temp_file("poll-config", "scene = 'neo'\nfiestas = 'none'\n");
        let cfg = Config::load(Some(&path), &[], false).unwrap();
        let mut p = Player::new(cfg, TermColors::default(), 80, 24)
            .ok()
            .unwrap();
        let ro = RunOpts {
            config_path: Some(path.clone()),
            overrides: vec![],
            saver: false,
        };
        assert!(poll_config(&mut p, &ro).is_none());
        // The mtime alone can be the same within one tick: set it.
        let rewrite = |text: &str, secs: u64| {
            std::fs::write(&path, text).unwrap();
            let f = std::fs::File::options().write(true).open(&path).unwrap();
            f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        rewrite(
            "scene = 'neo'\nfiestas = 'none'\ntheme = 'nope'\n",
            1_000_000,
        );
        assert!(matches!(poll_config(&mut p, &ro), Some(Err(_))));
        assert!(poll_config(&mut p, &ro).is_none());
        rewrite("scene = 'neo'\nfiestas = 'none'\nfps = 12\n", 2_000_000);
        assert!(matches!(poll_config(&mut p, &ro), Some(Ok(_))));
        assert_eq!(p.cfg.fps, 12);
        assert!(poll_config(&mut p, &ro).is_none());
    }

    /// Why config.toml was refused fits the HUD, the reason first: not the
    /// path, nor the several lines of a TOML error, nor every scene's name.
    #[test]
    fn a_refused_config_says_why_on_one_line() {
        let path = temp_file("brief", "scene = 'neo'\nfiestas = 'none'\n");
        let cfg = Config::load(Some(&path), &[], false).unwrap();
        let mut p = Player::new(cfg, TermColors::default(), 80, 24)
            .ok()
            .unwrap();
        let ro = RunOpts {
            config_path: Some(path.clone()),
            overrides: vec![],
            saver: false,
        };
        for (secs, text, want) in [
            (6_000_000, "scene = 'neo'\nfps = \n", "config: line 2: "),
            (6_000_001, "scene = 'nee'\n", "unknown scene 'nee' "),
            (6_000_002, "theme = 'nope'\n", "unknown theme 'nope' "),
        ] {
            std::fs::write(&path, text).unwrap();
            let f = std::fs::File::options().write(true).open(&path).unwrap();
            f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
            let Some(Err(why)) = poll_config(&mut p, &ro) else {
                panic!("{text}: taken");
            };
            assert!(why.starts_with(want), "{why}");
            assert!(!why.contains('\n'), "{why}");
            assert!(why.chars().count() <= HUD_LINE, "{why}");
        }
    }

    /// A reload refused for the preset it names is tried again when that
    /// file changes, not only when config.toml does (spec 8.6): saved
    /// broken again, the reason is said once more; saved good (or created),
    /// the reload goes through. With hollywood and another preset on
    /// screen, and with neo on screen and no preset.
    #[test]
    fn a_refused_preset_is_tried_again_when_its_file_changes() {
        let cases = [
            ("hollywood", true, true),
            ("hollywood", true, false),
            ("neo,hollywood", false, true),
        ];
        for (i, (scene, with_old, was_there)) in cases.into_iter().enumerate() {
            let old = temp_file(&format!("retry-old-{i}"), "titulares = ['Lo de antes']\n");
            let new = std::env::temp_dir().join(format!(
                "oxiper-app-{}-retry-new-{i}.toml",
                std::process::id()
            ));
            if was_there {
                std::fs::write(&new, "tema = \n").unwrap();
            } else {
                std::fs::remove_file(&new).ok();
            }
            let head = format!("scene = '{scene}'\nfiestas = 'none'\n");
            let first = if with_old {
                format!("{head}{}", naming(&old))
            } else {
                head.clone()
            };
            let path = temp_file(&format!("retry-config-{i}"), &first);
            let cfg = Config::load(Some(&path), &[], false).unwrap();
            let mut p = Player::new(cfg, TermColors::default(), 80, 24)
                .ok()
                .unwrap();
            let ro = RunOpts {
                config_path: Some(path.clone()),
                overrides: vec![],
                saver: false,
            };
            let on = p.info.name;
            std::fs::write(&path, format!("{head}fps = 12\n{}", naming(&new))).unwrap();
            let f = std::fs::File::options().write(true).open(&path).unwrap();
            f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000))
                .unwrap();
            let Some(Err(why)) = poll_config(&mut p, &ro) else {
                panic!("{scene}: a reload naming a broken preset was taken");
            };
            assert!(why.starts_with("preset: "), "{why}");
            assert!(poll_config(&mut p, &ro).is_none(), "{scene}");
            assert_eq!(p.refresh(), None, "{scene}");
            // Broken again, for the same reason: said once more, once.
            std::fs::write(&new, "tema = \n# otra vez\n").unwrap();
            let Some(Err(again)) = poll_config(&mut p, &ro) else {
                panic!("{scene}: a new bad save of the preset was not said");
            };
            if was_there {
                assert_eq!(again, why, "{scene}");
            }
            assert!(poll_config(&mut p, &ro).is_none(), "{scene}");
            assert_eq!(p.cfg.fps, 30, "{scene}");
            assert_eq!(p.info.name, on, "{scene}");
            // Fixed: the reload goes through as if config.toml were saved.
            std::fs::write(&new, "titulares = ['Ya quedo bien']\n").unwrap();
            assert!(
                matches!(poll_config(&mut p, &ro), Some(Ok(_))),
                "{scene}: the fixed preset was not taken"
            );
            assert_eq!(p.cfg.fps, 12, "{scene}");
            assert!(poll_config(&mut p, &ro).is_none(), "{scene}");
            if p.info.name == "hollywood" {
                assert!(bottom_row(&mut p).contains("YA QUEDO BIEN"), "{scene}");
            }
        }
    }

    /// A reload that names a preset with dropped entries says how many
    /// (spec 8.6); one that keeps the preset in use says nothing of it.
    #[test]
    fn a_reload_onto_a_new_preset_counts_its_warnings() {
        let path = temp_file("warn-config", "scene = 'hollywood'\nfiestas = 'none'\n");
        let one = temp_file("warn-one", "titulares = ['GNU no es Unix', 'Hola {n']\n");
        let two = temp_file("warn-two", "titulares = ['Bien', 'Hola {n', 'Adios {n']\n");
        let cfg = Config::load(Some(&path), &[], false).unwrap();
        let mut p = Player::new(cfg, TermColors::default(), 80, 24)
            .ok()
            .unwrap();
        let ro = RunOpts {
            config_path: Some(path.clone()),
            overrides: vec![],
            saver: false,
        };
        let head = "scene = 'hollywood'\nfiestas = 'none'\n";
        for (secs, text, want) in [
            (
                5_000_000,
                format!("{head}{}", naming(&one)),
                "config reloaded · preset: 1 warning",
            ),
            (
                5_000_001,
                format!("{head}fps = 12\n{}", naming(&one)),
                "config reloaded",
            ),
            (
                5_000_002,
                format!("{head}{}", naming(&two)),
                "config reloaded · preset: 2 warnings",
            ),
            (5_000_003, head.to_string(), "config reloaded"),
        ] {
            std::fs::write(&path, &text).unwrap();
            let f = std::fs::File::options().write(true).open(&path).unwrap();
            f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
            let Some(Ok(r)) = poll_config(&mut p, &ro) else {
                panic!("{text}: not reloaded");
            };
            assert_eq!(r.note(), want, "{text}");
            assert!(r.note().chars().count() <= HUD_LINE);
        }
    }

    /// `r` on the set while the preset is bad: the scene built again says
    /// the reason once more, and the HUD keeps the number readable beside it.
    #[test]
    fn a_reason_does_not_hide_the_number() {
        let path = temp_file("seed-and-reason", "titulares = ['Primero']\n");
        let mut p = player(&format!(
            "scene = 'hollywood'\nfiestas = 'none'\nset_mode = true\n{}",
            naming(&path)
        ))
        .ok()
        .unwrap();
        std::fs::write(&path, "titulares = [\n'Uno',\n").unwrap();
        let mut hud = Hud::new();
        let Some(Err(why)) = p.refresh() else {
            panic!("a bad save was not said");
        };
        hud.show_reason(why.clone());
        assert_eq!(hud.text, why);
        p.reseed();
        let note = p.seed_note().unwrap();
        hud.show_seed(note.clone());
        let Some(Err(again)) = p.refresh() else {
            panic!("the scene built again did not say it");
        };
        hud.show_reason(again);
        assert!(
            hud.text.starts_with(&format!("{note} · preset: ")),
            "{}",
            hud.text
        );
        assert!(hud.text.chars().count() <= HUD_LINE, "{}", hud.text);
        assert!(hud.until >= Instant::now() + Duration::from_secs_f32(SEED_SECS));
        // Another reason meanwhile keeps the number too.
        hud.show_reason("preset: the file is empty".into());
        assert_eq!(hud.text, format!("{note} · preset: the file is empty"));
        // Once anything else is said, a reason is a reason.
        hud.show("eggs off".into(), 1.2);
        hud.show_reason("preset: the file is empty".into());
        assert_eq!(hud.text, "preset: the file is empty");
        let long = joined("hollywood · seed 8964", &"x".repeat(80));
        assert_eq!(long.chars().count(), HUD_LINE);
        assert!(long.starts_with("hollywood · seed 8964 · x") && long.ends_with('…'));
    }

    /// A grown bonsai lets the loop sleep for a second at a time: its wait
    /// and the playlist's clock get the whole second, not a tenth of it. A
    /// stall that nobody planned is still not caught up.
    #[test]
    fn a_still_scene_keeps_real_time() {
        let mut p = player(
            "scene = 'bonsai,neo'\nfiestas = 'none'\n\
             [scenes.bonsai]\nlife = 5\nstep = 0.0001\ninfinite = true\nwait = 60.0\n",
        )
        .ok()
        .unwrap();
        for _ in 0..90 {
            p.advance(played(1.0 / 30.0, 1.0 / 30.0));
        }
        let (left, elapsed) = (p.next_change(), p.elapsed);
        assert!((50.0..60.0).contains(&left), "{left}");
        for _ in 0..10 {
            p.advance(played(1.0, 1.0));
        }
        let waited = left - p.next_change();
        assert!((waited - 10.0).abs() < 0.01, "{waited}");
        assert!((p.elapsed - elapsed - 10.0).abs() < 0.01);
        assert!(played(3600.0, 1.0) < 1.2);
        assert!(played(3600.0, 0.0) <= STEP);
    }

    /// `background = "theme"` is the background of the theme on screen, not
    /// of the one oxiper started with.
    #[test]
    fn the_background_follows_the_theme() {
        let mut p = player(
            "scene = 'dvd,rain'\nfiestas = 'none'\ntheme = 'nord'\nbackground = 'theme'\n\
             [scenes.rain]\ntheme = 'dracula'\n",
        )
        .ok()
        .unwrap();
        let mut c = Canvas::new(p.w, p.h, p.canvas_bg());
        let mut shows = |p: &mut Player, theme: &str| {
            let bg = Theme::builtin(theme).unwrap().bg;
            p.frame(&mut c);
            let n = c.cells().iter().filter(|cell| cell.bg == bg).count();
            assert!(n > c.cells().len() / 2, "{theme}: {n} cells");
        };
        shows(&mut p, "nord");
        p.step_scene(1);
        shows(&mut p, "dracula");
        p.step_scene(-1);
        shows(&mut p, "nord");
        p.step_theme(1);
        let next = p.theme.name.clone();
        assert_ne!(next, "nord");
        shows(&mut p, &next);
    }

    /// `-` never speeds up what the config set slower than the key goes.
    #[test]
    fn the_minus_key_only_slows_down() {
        assert_eq!(slower(1.0), 0.8);
        assert_eq!(slower(0.06), 0.05);
        assert_eq!(slower(0.05), 0.05);
        assert_eq!(slower(0.02), 0.02);
    }

    /// A reload that only changes `shuffle` puts the playlist in its new
    /// order and leaves the scene on screen where it was.
    #[test]
    fn a_reload_of_the_shuffle_reorders_the_playlist() {
        let cfg = |shuffle: bool| {
            Config::from_toml(&format!(
                "scene = 'all'\nseed = 7\nfiestas = 'none'\nshuffle = {shuffle}\n"
            ))
        };
        let plain: Vec<usize> = (0..scenes::ALL.len()).collect();
        let mut p = Player::new(cfg(true), TermColors::default(), 80, 24)
            .ok()
            .unwrap();
        assert_ne!(p.order, plain);
        for shuffle in [false, true] {
            let on = p.info.name;
            p.reload(cfg(shuffle)).unwrap();
            assert_eq!(p.info.name, on);
            assert_eq!(p.cfg.scenes[p.order[p.pos]].name, on);
            assert_eq!(p.order == plain, !shuffle);
        }
    }

    /// Every scene survives every holiday's days at odd sizes, with the
    /// holiday changing under it (at midnight, on a config reload) and
    /// ending, and the overlay drawn on top.
    #[test]
    fn scenes_survive_every_fiesta() {
        let days = fiesta_days();
        assert!(days.len() > Kind::ALL.len());
        // One thread per scene: this is the slowest test.
        std::thread::scope(|s| {
            for info in scenes::ALL {
                let days = &days;
                s.spawn(move || {
                    let cfg = Config::from_toml(&format!(
                        "scene = '{}'\nseed = 7\nfiestas = 'none'\n",
                        info.name
                    ));
                    let mut p = Player::new(cfg, TermColors::default(), 80, 24).unwrap();
                    for &fiesta in days.iter().chain([&Fiesta::NONE]) {
                        p.set_fiesta(fiesta);
                        for &(w, h) in &[(80u16, 24u16), (1, 1), (2, 3), (7, 2), (13, 5), (300, 90)]
                        {
                            p.resize(w, h);
                            let mut c = Canvas::new(w, h, Color::Reset);
                            for i in 0..32 {
                                p.update(if i < 30 { 1.0 / 30.0 } else { 5.0 });
                                c.clear();
                                p.draw(&mut c);
                            }
                        }
                    }
                });
            }
        });
    }

    /// Outside set mode `r` and the arrow keys draw the seeds they always drew.
    #[test]
    fn reseeding_draws_the_seeds_it_always_drew() {
        for (shuffle, want) in [
            (
                false,
                [
                    14266376187910451857u64,
                    4104141878723513376,
                    13250119348504322419,
                    8875224889773325713,
                    2148687651783032108,
                ],
            ),
            (
                true,
                [
                    13250119348504322419,
                    8875224889773325713,
                    2148687651783032108,
                    3053616117984519433,
                    14602987178384512605,
                ],
            ),
        ] {
            let mut p = player(&format!(
                "scene = 'neo,fire,rain'\nseed = 7\nshuffle = {shuffle}\nfiestas = 'none'\n"
            ))
            .ok()
            .unwrap();
            let mut got = vec![p.seed];
            p.reseed();
            got.push(p.seed);
            p.step_scene(1);
            got.push(p.seed);
            p.step_scene(-1);
            got.push(p.seed);
            p.reseed();
            got.push(p.seed);
            assert_eq!(got, want, "shuffle {shuffle}");
        }
    }

    /// On the set the calendar is not looked at: only a forced holiday is on.
    #[test]
    fn only_a_forced_holiday_reaches_the_set() {
        use crate::fiesta::Setting;
        let f = Fiesta::height(Kind::Navidad);
        assert_eq!(set_day(Setting::Fixed(f)), f);
        assert_eq!(set_day(Setting::Auto), Fiesta::NONE);
        assert_eq!(set_day(Setting::Off), Fiesta::NONE);
    }

    /// The `Player` on the set: a forced holiday stays, and the date is
    /// never looked at, at start-up or a minute later.
    #[test]
    fn the_calendar_stays_out_of_set_mode() {
        let mut p = player("scene = 'neo'\nset_mode = true\nfiestas = 'navidad'\n")
            .ok()
            .unwrap();
        assert!(p.fiesta.is(Kind::Navidad));
        p.watch_calendar(61.0);
        assert!(p.fiesta.is(Kind::Navidad));
        for fiestas in ["none", "auto"] {
            let mut p = player(&format!(
                "scene = 'neo'\nset_mode = true\nfiestas = '{fiestas}'\n"
            ))
            .ok()
            .unwrap();
            assert_eq!(p.fiesta, Fiesta::NONE, "{fiestas}");
            p.watch_calendar(61.0);
            assert_eq!(p.fiesta, Fiesta::NONE, "{fiestas}");
        }
    }

    /// On the set the playlist does not move on by itself.
    #[test]
    fn the_playlist_stays_on_the_set() {
        let mut p = player("scene = 'neo,fire'\nduration = 1\nfiestas = 'none'\n")
            .ok()
            .unwrap();
        assert!(p.cycles());
        p.toggle_set();
        assert!(!p.cycles());
        let mut p = player("scene = 'neo'\nduration = 1\nfiestas = 'none'\n")
            .ok()
            .unwrap();
        assert!(!p.cycles());
        p.toggle_set();
        assert!(!p.cycles());
    }

    /// `s` builds the scene again on the set, with the seed and the theme
    /// it had.
    #[test]
    fn s_rebuilds_and_keeps_what_it_can() {
        let mut p = player("scene = 'neo'\nseed = 7\nfiestas = 'none'\n")
            .ok()
            .unwrap();
        let seed = p.seed;
        assert!(!p.set && !p.opts.set_mode());
        assert_eq!(p.toggle_set(), "set mode on · seed 7");
        assert!(p.set && p.opts.set_mode());
        assert_eq!(p.seed, seed);
        assert_eq!(p.toggle_set(), "set mode off");
        assert!(!p.set && !p.opts.set_mode());
        p.step_theme(1);
        let stepped = p.theme.name.clone();
        assert_ne!(stepped, "classic");
        p.toggle_set();
        p.toggle_set();
        assert_eq!(p.theme.name, stepped);
        assert_eq!(p.seed, seed);
    }

    /// `s` sets the eggs again (spec 9.3), and says so when that flips
    /// what they were: off with `set_eggs` off, on again going off, on
    /// again over an `e` that had them off.
    #[test]
    fn s_says_when_it_flips_the_eggs() {
        let mut p = player("scene = 'neo'\nseed = 7\nfiestas = 'none'\nset_eggs = false\n")
            .ok()
            .unwrap();
        assert_eq!(p.toggle_set(), "set mode on · seed 7 · eggs off");
        assert!(!p.eggs_on);
        assert_eq!(p.toggle_set(), "set mode off · eggs on");
        assert!(p.eggs_on);
        let mut p = player("scene = 'neo'\nseed = 7\nfiestas = 'none'\n")
            .ok()
            .unwrap();
        assert!(!p.toggle_eggs());
        assert_eq!(p.toggle_set(), "set mode on · seed 7 · eggs on");
        assert!(p.eggs_on);
        assert_eq!(p.toggle_set(), "set mode off");
        assert!(p.toggle_set().chars().count() <= HUD_LINE);
    }

    /// A reload changes set mode only when the config's own `set_mode`
    /// changed: the key's choice outlives an unrelated edit.
    #[test]
    fn the_last_word_wins() {
        let cfg = |set: bool, fps: u32| {
            Config::from_toml(&format!(
                "scene = 'neo'\nfiestas = 'none'\nset_mode = {set}\nfps = {fps}\n"
            ))
        };
        let mut p = Player::new(cfg(false, 30), TermColors::default(), 80, 24)
            .ok()
            .unwrap();
        assert!(!p.set);
        p.toggle_set();
        p.reload(cfg(false, 12)).unwrap();
        assert!(p.set && p.opts.set_mode());
        p.reload(cfg(true, 12)).unwrap();
        assert!(p.set && p.opts.set_mode());
        p.reload(cfg(false, 12)).unwrap();
        assert!(!p.set && !p.opts.set_mode());
    }

    /// A forced `egg_rate`: an egg at once, and again whenever one ends.
    const FORCED: &str = "egg_rate = 1000000.0\n";

    /// On the set the eggs play as they do anywhere (spec 9.3).
    #[test]
    fn eggs_play_on_the_set() {
        let p = player(&format!(
            "scene = 'neo'\nfiestas = 'none'\nset_mode = true\n{FORCED}"
        ))
        .ok()
        .unwrap();
        assert!(p.eggs.active());
    }

    /// With `set_eggs` off nothing plays on the set: not the roll, not a
    /// forced rate, not `E`.
    #[test]
    fn set_eggs_off_silences_every_route() {
        let mut p = player(&format!(
            "scene = 'neo'\nfiestas = 'none'\nset_mode = true\nset_eggs = false\n{FORCED}"
        ))
        .ok()
        .unwrap();
        assert!(!p.eggs.active());
        for _ in 0..100 {
            p.update(1.0 / 30.0);
        }
        assert!(!p.eggs.active());
        p.roll_egg(3600.0, true);
        assert!(!p.eggs.active());
        assert!(!p.start_egg());
        assert!(!p.eggs.active());
    }

    /// `e` cuts the egg that is playing in the same call, and lets them
    /// play again; on the set and off it.
    #[test]
    fn e_cuts_the_egg() {
        for set in [true, false] {
            let mut p = player(&format!(
                "scene = 'neo'\nfiestas = 'none'\nset_mode = {set}\n{FORCED}"
            ))
            .ok()
            .unwrap();
            assert!(p.eggs.active(), "set mode {set}");
            assert!(!p.toggle_eggs());
            assert!(!p.eggs.active(), "set mode {set}");
            p.update(1.0 / 30.0);
            assert!(!p.eggs.active(), "set mode {set}");
            assert!(p.toggle_eggs());
            assert!(p.start_egg(), "set mode {set}");
            assert!(p.eggs.active(), "set mode {set}");
        }
    }

    /// Whatever turns the switch off cuts the egg that is playing: going
    /// into set mode with `set_eggs` off, or a reload that turns
    /// `set_eggs` off on the set.
    #[test]
    fn switching_off_cuts_the_egg() {
        let cfg = |set_eggs: bool| {
            Config::from_toml(&format!(
                "scene = 'neo'\nfiestas = 'none'\nset_eggs = {set_eggs}\n{FORCED}"
            ))
        };
        let mut p = Player::new(cfg(false), TermColors::default(), 80, 24)
            .ok()
            .unwrap();
        assert!(p.eggs.active());
        p.toggle_set();
        assert!(!p.eggs.active());
        // Turning it on starts none; the forced rate does, on the next frame.
        p.reload(cfg(true)).unwrap();
        assert!(!p.eggs.active());
        p.update(1.0 / 30.0);
        assert!(p.eggs.active());
        p.reload(cfg(false)).unwrap();
        assert!(!p.eggs.active());
        p.update(1.0 / 30.0);
        assert!(!p.eggs.active());
    }

    /// Going into set mode the switch takes `set_eggs`; coming out it is on.
    #[test]
    fn the_switch_follows_set_mode() {
        let mut p = player("scene = 'neo'\nfiestas = 'none'\nset_eggs = false\n")
            .ok()
            .unwrap();
        assert!(p.start_egg());
        p.eggs.stop();
        p.toggle_set();
        assert!(!p.start_egg());
        assert!(!p.eggs.active());
        p.toggle_set();
        assert!(p.start_egg());
        assert!(p.eggs.active());
    }

    /// A reload sets the switch again only when `set_eggs` itself changed:
    /// the key's choice outlives an unrelated edit.
    #[test]
    fn a_reload_leaves_the_keys_choice() {
        let cfg = |set_eggs: bool, fps: u32| {
            Config::from_toml(&format!(
                "scene = 'neo'\nfiestas = 'none'\nset_mode = true\nset_eggs = {set_eggs}\nfps = {fps}\n"
            ))
        };
        let mut p = Player::new(cfg(true, 30), TermColors::default(), 80, 24)
            .ok()
            .unwrap();
        assert!(!p.toggle_eggs());
        p.reload(cfg(true, 12)).unwrap();
        assert!(!p.start_egg());
        p.reload(cfg(false, 12)).unwrap();
        assert!(!p.start_egg());
        p.reload(cfg(true, 12)).unwrap();
        assert!(p.start_egg());
    }

    /// On a set whose holiday is not forced only the everyday eggs can
    /// play, whatever the date: a holiday's eggs never start, even forced.
    /// (That the `Player`'s day is none there is
    /// `the_calendar_stays_out_of_set_mode`.)
    #[test]
    fn only_everyday_eggs_on_an_unforced_set() {
        let seasonal: Vec<&str> = eggs::ALL
            .iter()
            .filter(|i| i.fiesta != Kind::None)
            .map(|i| i.name)
            .collect();
        let mut p = player(&format!(
            "scene = 'neo'\nfiestas = 'auto'\nset_mode = true\neggs = '{}'\n{FORCED}",
            seasonal.join(",")
        ))
        .ok()
        .unwrap();
        assert!(!p.eggs.active());
        p.update(1.0 / 30.0);
        assert!(p.start_egg());
        assert!(!p.eggs.active());
    }

    /// Every scene is built and run on the set (the shape of
    /// `scenes_survive_sizes_and_time`).
    #[test]
    fn every_scene_survives_set_mode() {
        std::thread::scope(|s| {
            for info in scenes::ALL {
                s.spawn(move || {
                    let cfg = Config::from_toml(&format!(
                        "scene = '{}'\ntheme = 'classic'\nseed = 7\nfiestas = 'none'\nset_mode = true\n",
                        info.name
                    ));
                    let mut p = Player::new(cfg, TermColors::default(), 80, 24).unwrap();
                    assert!(p.opts.set_mode());
                    for &(w, h) in &[(80u16, 24u16), (1, 1), (2, 3), (7, 2), (300, 90), (40, 12)] {
                        p.resize(w, h);
                        let mut c = Canvas::new(w, h, Color::Reset);
                        for _ in 0..240 {
                            p.update(1.0 / 30.0);
                            c.clear();
                            p.draw(&mut c);
                        }
                        // A few huge steps, like after a suspend.
                        for _ in 0..3 {
                            p.update(5.0);
                            c.clear();
                            p.draw(&mut c);
                        }
                    }
                });
            }
        });
    }

    /// A playlist with hollywood first, on the set or off it, with no `seed`.
    fn seeds_toml(shuffle: bool, set: bool) -> String {
        format!(
            "scene = 'hollywood,neo,fire'\nshuffle = {shuffle}\nfiestas = 'none'\nset_mode = {set}\n"
        )
    }

    /// The run started again from a number written down as `seed =`.
    fn written(shuffle: bool, n: u64) -> Player {
        player(&format!("{}seed = {n}\n", seeds_toml(shuffle, true)))
            .ok()
            .unwrap()
    }

    /// The number on the HUD, written down as `seed =`, leads to the same
    /// scene seed: after `r`, at start-up and after `s` (spec 9.4).
    #[test]
    fn a_written_seed_brings_the_scene_back() {
        for shuffle in [false, true] {
            let mut p = player(&seeds_toml(shuffle, true)).ok().unwrap();
            p.reseed();
            let n = p.seed_no().unwrap();
            assert!((1..=9999).contains(&n), "shuffle {shuffle}: r drew {n}");
            assert_eq!(written(shuffle, n).seed, p.seed, "shuffle {shuffle}: r");
            // At start-up the playlist is shuffled as `seed = n` shuffles it,
            // so the number brings back the first scene of the run too.
            for _ in 0..5 {
                let p = player(&seeds_toml(shuffle, true)).ok().unwrap();
                let n = p.seed_no().unwrap();
                assert!((1..=9999).contains(&n), "shuffle {shuffle}: start drew {n}");
                let q = written(shuffle, n);
                assert_eq!(q.seed, p.seed, "shuffle {shuffle}: start");
                assert_eq!(q.info.name, p.info.name, "shuffle {shuffle}: start");
            }
            let mut p = player(&seeds_toml(shuffle, false)).ok().unwrap();
            p.reseed();
            p.toggle_set();
            let n = p.seed_no().unwrap();
            assert!((1..=9999).contains(&n), "shuffle {shuffle}: s drew {n}");
            assert_eq!(written(shuffle, n).seed, p.seed, "shuffle {shuffle}: s");
        }
    }

    /// On the set hollywood's panes come from the number (spec 11.6): after
    /// `r`, the number on the HUD as `seed =` gives the same rectangles and
    /// kinds at the same size. The panes are the scene's own, out of reach
    /// here, so the first frames are compared: every pane's corner, edges and
    /// title (its process name) are in them.
    #[test]
    fn the_layout_is_the_plans() {
        let toml = "scene = 'hollywood'\nfiestas = 'none'\nset_mode = true\n";
        let start = |toml: &str, w, h| {
            Player::new(Config::from_toml(toml), TermColors::default(), w, h)
                .ok()
                .unwrap()
        };
        let frame = |p: &mut Player| {
            let mut c = Canvas::new(p.w, p.h, Color::Reset);
            p.draw(&mut c);
            c
        };
        for (w, h) in [(67, 60), (120, 33), (213, 60)] {
            let mut p = start(toml, w, h);
            p.reseed();
            let n = p.seed_no().unwrap();
            let mut q = start(&format!("{toml}seed = {n}\n"), w, h);
            assert_eq!(q.seed, p.seed, "{w}x{h}: {n}");
            let (a, b) = (frame(&mut p), frame(&mut q));
            let corners = a.cells().iter().filter(|c| c.ch == '\u{250c}').count();
            assert!(corners >= 3, "{w}x{h}: {corners} panes\n{}", a.to_text());
            assert!(a.cells() == b.cells(), "{w}x{h} seed {n}\n{}", a.to_text());
        }
    }

    /// `s` off and on again keeps the number and the seed: none is drawn,
    /// and the note says the number it keeps.
    #[test]
    fn s_off_and_on_keeps_the_number() {
        let mut p = player(&seeds_toml(false, true)).ok().unwrap();
        let (n, seed) = (p.seed_no(), p.seed);
        assert!(n.is_some());
        assert_eq!(p.toggle_set(), "set mode off");
        assert_eq!(
            p.toggle_set(),
            format!("set mode on · seed {}", n.unwrap_or_default())
        );
        assert_eq!((p.seed_no(), p.seed), (n, seed));
    }

    /// A `seed` from the config is already a number that can be written down.
    #[test]
    fn a_seed_from_the_config_is_its_own_number() {
        let mut p = player(&format!("{}seed = 4821\n", seeds_toml(false, true)))
            .ok()
            .unwrap();
        let seed = p.seed;
        assert_eq!(p.seed_no(), Some(4821));
        p.toggle_set();
        p.toggle_set();
        assert_eq!((p.seed_no(), p.seed), (Some(4821), seed));
    }

    /// On the set the arrow keys draw a number as `r` does, and the HUD
    /// says it with the scene's name.
    #[test]
    fn the_arrows_draw_a_number_too() {
        for shuffle in [false, true] {
            let mut p = player(&seeds_toml(shuffle, true)).ok().unwrap();
            p.step_scene(1);
            let n = p.seed_no().unwrap();
            assert!((1..=9999).contains(&n), "shuffle {shuffle}: {n}");
            assert_eq!(written(shuffle, n).seed, p.seed, "shuffle {shuffle}");
            assert_eq!(p.seed_note(), Some(format!("{} · seed {n}", p.info.name)));
            p.reseed();
            let n = p.seed_no().unwrap();
            assert_eq!(p.seed_note(), Some(format!("{} · seed {n}", p.info.name)));
        }
    }

    /// The arrow keys still change the scene on the set.
    #[test]
    fn the_arrows_still_change_the_scene_on_the_set() {
        let mut p = player(&seeds_toml(false, false)).ok().unwrap();
        p.toggle_set();
        let name = p.info.name;
        p.step_scene(1);
        assert_ne!(p.info.name, name);
        let name = p.info.name;
        p.step_scene(-1);
        assert_ne!(p.info.name, name);
    }

    /// Outside set mode `r` and the arrows leave no number; `s` then draws one.
    #[test]
    fn outside_set_mode_there_is_no_number() {
        let mut p = player("scene = 'neo,fire'\nseed = 7\nfiestas = 'none'\n")
            .ok()
            .unwrap();
        assert_eq!(p.seed_no(), Some(7));
        p.reseed();
        assert_eq!(p.seed_no(), None);
        assert_eq!(p.seed_note(), None);
        let note = p.toggle_set();
        let n = p.seed_no().unwrap();
        assert!((1..=9999).contains(&n), "{n}");
        assert_eq!(note, format!("set mode on · seed {n}"));
        p.toggle_set();
        assert_eq!(p.seed_no(), Some(n));
        p.step_scene(1);
        assert_eq!(p.seed_no(), None);
    }

    /// A reload that turns set mode on draws a number as `s` does, one that
    /// `seed =` leads back to; one that keeps it on draws none.
    #[test]
    fn a_reload_onto_the_set_draws_a_number() {
        for shuffle in [false, true] {
            let mut p = player(&seeds_toml(shuffle, false)).ok().unwrap();
            assert_eq!(p.seed_no(), None);
            p.reload(Config::from_toml(&seeds_toml(shuffle, true)))
                .unwrap();
            assert!(p.set);
            let n = p.seed_no().unwrap();
            assert!((1..=9999).contains(&n), "shuffle {shuffle}: {n}");
            assert_eq!(written(shuffle, n).seed, p.seed, "shuffle {shuffle}");
            let seed = p.seed;
            p.reload(Config::from_toml(&format!(
                "{}fps = 12\n",
                seeds_toml(shuffle, true)
            )))
            .unwrap();
            assert_eq!((p.seed_no(), p.seed), (Some(n), seed), "shuffle {shuffle}");
        }
    }

    /// A reload that changes `shuffle`, or the playlist's length with
    /// shuffle on, leaves no stale number: off the set `s` then draws one
    /// that `seed =` leads back to; on the set the reload draws one.
    #[test]
    fn a_reload_of_the_shuffle_leaves_no_stale_number() {
        for shuffle in [false, true] {
            let mut p = player(&format!("{}seed = 7\n", seeds_toml(shuffle, false)))
                .ok()
                .unwrap();
            assert_eq!(p.seed_no(), Some(7));
            p.reload(Config::from_toml(&seeds_toml(!shuffle, false)))
                .unwrap();
            assert_eq!(p.seed_no(), None, "shuffle {shuffle}");
            p.toggle_set();
            let n = p.seed_no().unwrap();
            assert_eq!(written(!shuffle, n).seed, p.seed, "shuffle {shuffle}: s");
            let mut p = player(&seeds_toml(shuffle, true)).ok().unwrap();
            p.reload(Config::from_toml(&seeds_toml(!shuffle, true)))
                .unwrap();
            let n = p.seed_no().unwrap();
            assert_eq!(written(!shuffle, n).seed, p.seed, "shuffle {shuffle}: set");
            p.reseed();
            let n = p.seed_no().unwrap();
            assert_eq!(written(!shuffle, n).seed, p.seed, "shuffle {shuffle}: r");
        }
        let two = "scene = 'hollywood,neo'\nshuffle = true\nfiestas = 'none'\nset_mode = true\n";
        let mut p = player(&seeds_toml(true, true)).ok().unwrap();
        p.reload(Config::from_toml(two)).unwrap();
        let n = p.seed_no().unwrap();
        let q = player(&format!("{two}seed = {n}\n")).ok().unwrap();
        assert_eq!(q.seed, p.seed, "two scenes: {n}");
    }
}
