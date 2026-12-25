//! The org chart as a picture (P24; TS `routes/org-chart-svg.ts`): who is
//! shown, where the cards are, and how each of the five styles draws them.
//! Making the PNG blocks: call it with `blocking`.
//!
//! The icons are from Twemoji, see `assets/org-chart/PROVENANCE.md`.

use std::collections::HashMap;
use std::fmt::Write;
use std::ops::RangeInclusive;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use paperclip_domain::{Agent, AgentRole, AgentStatus};
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{self, fontdb};
use uuid::Uuid;

use crate::services::agent_pictures::encoded;
use crate::services::svg::escape;

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 640;

/// More agents than this are not all shown.
const MOST_AGENTS: usize = 20;
const MOST_SIDE_BY_SIDE: usize = 8;
const MOST_REPORTS: usize = 6;
const MOST_LEVELS: usize = 10;
/// Of the agents that are only a dot on the card of whom they work for.
const MOST_DOTS: usize = 80;
const MOST_LETTERS: usize = 60;
/// That one picture takes for letters which its usual font lacks. Each is read
/// from the disk.
const MOST_FONTS: usize = 12;

const CARD_HEIGHT: f64 = 96.0;
const CARD_WIDTH: f64 = 150.0;
const CARD_SPACE: f64 = 22.0;
const ICON_RADIUS: f64 = 17.0;
/// How much of its circle an icon fills.
const ICON_SCALE: f64 = 1.3;
const GAP_X: f64 = 24.0;
const GAP_Y: f64 = 56.0;
const EDGE: f64 = 48.0;
/// Below the name of the program.
const TOP: f64 = EDGE + 24.0;
const DOT: f64 = 14.0;
const DOT_STEP: f64 = DOT + 6.0;
const DOT_SPACE: f64 = 10.0;
const DOTS_IN_ROW: usize = 8;
/// Of a letter, for its size.
const LETTER_WIDTH: f64 = 0.58;

/// How an agent is shown, by what it does.
struct Kind {
    label: &'static str,
    code: &'static str,
    /// Of the circle behind the icon, on a light page.
    light: &'static str,
    accent: &'static str,
    icon: &'static str,
}

macro_rules! kind {
    ($label:literal, $code:literal, $light:literal, $accent:literal, $icon:literal) => {
        Kind {
            label: $label,
            code: $code,
            light: $light,
            accent: $accent,
            icon: include_str!(concat!("../../assets/org-chart/", $icon, ".svg")),
        }
    };
}

static CEO: Kind = kind!(
    "Chief Executive",
    "chief_executive",
    "#fef3c7",
    "#f0883e",
    "crown"
);
static CTO: Kind = kind!(
    "Technology",
    "chief_technology",
    "#dbeafe",
    "#58a6ff",
    "laptop"
);
static CMO: Kind = kind!(
    "Marketing",
    "chief_marketing",
    "#dcfce7",
    "#3fb950",
    "globe"
);
static CFO: Kind = kind!("Finance", "chief_financial", "#fef3c7", "#f0883e", "chart");
static COO: Kind = kind!(
    "Operations",
    "chief_operating",
    "#e0f2fe",
    "#58a6ff",
    "gear"
);
static ENGINEER: Kind = kind!("Engineering", "engineer", "#f3e8ff", "#bc8cff", "keyboard");
static QUALITY: Kind = kind!(
    "Quality",
    "quality_assurance",
    "#ffe4e6",
    "#f778ba",
    "microscope"
);
static DESIGN: Kind = kind!("Design", "designer", "#fce7f3", "#79c0ff", "wand");
static OPERATIONS: Kind = kind!("Operations", "operations", "#e0f2fe", "#58a6ff", "gear");
static AGENT: Kind = kind!("Agent", "agent", "#f3e8ff", "#bc8cff", "person");
/// Above those who work for nobody.
static COMPANY: Kind = kind!("Company", "company", "#f3e8ff", "#bc8cff", "person");

fn kind_of(agent: &Agent) -> &'static Kind {
    match (agent.name.to_lowercase().as_str(), agent.role) {
        ("ceo", _) | (_, AgentRole::Ceo) => &CEO,
        ("cto", _) | (_, AgentRole::Cto) => &CTO,
        ("cmo", _) | (_, AgentRole::Cmo) => &CMO,
        ("cfo", _) | (_, AgentRole::Cfo) => &CFO,
        ("coo", _) => &COO,
        (_, AgentRole::Engineer) => &ENGINEER,
        (_, AgentRole::Qa) => &QUALITY,
        (_, AgentRole::Designer) => &DESIGN,
        (_, AgentRole::Devops) => &OPERATIONS,
        _ => &AGENT,
    }
}

#[derive(Clone, Copy)]
enum Label {
    Plain,
    Capitals,
    Code,
}

pub(crate) struct Style {
    page: &'static str,
    card: &'static str,
    border: &'static str,
    radius: u32,
    line: &'static str,
    line_width: f64,
    name: &'static str,
    name_size: u32,
    role: &'static str,
    role_size: u32,
    label: Label,
    font: &'static str,
    mark: &'static str,
    /// The circle of an icon and its edge. None on a light page, where each
    /// kind has its own.
    circle: Option<(&'static str, &'static str)>,
    /// Card and border of the head of the company.
    head: Option<(&'static str, &'static str)>,
    has_shadow: bool,
    has_bar: bool,
    defs: &'static str,
    behind: &'static str,
}

const SANS: &str = "Inter, -apple-system, BlinkMacSystemFont, sans-serif";
const MONO: &str = "'JetBrains Mono', 'SF Mono', monospace";

const MONOCHROME: Style = Style {
    page: "#18181b",
    card: "#18181b",
    border: "#27272a",
    radius: 6,
    line: "#3f3f46",
    line_width: 1.5,
    name: "#fafafa",
    name_size: 14,
    role: "#71717a",
    role_size: 11,
    label: Label::Plain,
    font: SANS,
    mark: "rgba(255,255,255,0.25)",
    circle: Some(("rgba(255,255,255,0.06)", "rgba(255,255,255,0.08)")),
    head: None,
    has_shadow: false,
    has_bar: false,
    defs: "",
    behind: "",
};

const NEBULA: Style = Style {
    page: "#0f0c29",
    card: "rgba(255,255,255,0.07)",
    border: "rgba(255,255,255,0.12)",
    line: "rgba(255,255,255,0.25)",
    name: "#ffffff",
    role: "rgba(255,255,255,0.45)",
    mark: "rgba(255,255,255,0.2)",
    defs: r##"<linearGradient id="sky" x1="0" y1="0" x2="1" y2="1">
<stop offset="0%" stop-color="#0f0c29"/><stop offset="50%" stop-color="#302b63"/>
<stop offset="100%" stop-color="#24243e"/></linearGradient>
<radialGradient id="glow1" cx="25%" cy="30%" r="40%">
<stop offset="0%" stop-color="rgba(99,102,241,0.12)"/><stop offset="100%" stop-color="rgba(99,102,241,0)"/>
</radialGradient>
<radialGradient id="glow2" cx="75%" cy="65%" r="35%">
<stop offset="0%" stop-color="rgba(168,85,247,0.08)"/><stop offset="100%" stop-color="rgba(168,85,247,0)"/>
</radialGradient>"##,
    behind: r##"<rect width="100%" height="100%" fill="url(#sky)" rx="6"/>
<rect width="100%" height="100%" fill="url(#glow1)"/>
<rect width="100%" height="100%" fill="url(#glow2)"/>"##,
    ..MONOCHROME
};

const CIRCUIT: Style = Style {
    page: "#0c0c0e",
    card: "rgba(99,102,241,0.04)",
    border: "rgba(99,102,241,0.18)",
    radius: 5,
    line: "rgba(99,102,241,0.35)",
    name: "#e4e4e7",
    name_size: 13,
    role: "#6366f1",
    role_size: 10,
    label: Label::Capitals,
    mark: "rgba(99,102,241,0.3)",
    circle: Some(("rgba(99,102,241,0.08)", "rgba(99,102,241,0.15)")),
    head: Some(("rgba(168,85,247,0.06)", "rgba(168,85,247,0.35)")),
    ..MONOCHROME
};

const WARMTH: Style = Style {
    page: "#fafaf9",
    card: "#ffffff",
    border: "#e7e5e4",
    line: "#d6d3d1",
    line_width: 2.0,
    name: "#1c1917",
    role: "#78716c",
    mark: "rgba(0,0,0,0.25)",
    circle: None,
    has_shadow: true,
    defs: r#"<filter id="shadow" x="-10%" y="-10%" width="120%" height="125%">
<feDropShadow dx="0" dy="1" stdDeviation="2" flood-color="rgba(0,0,0,0.05)"/>
<feDropShadow dx="0" dy="1" stdDeviation="1" flood-color="rgba(0,0,0,0.03)"/></filter>"#,
    ..MONOCHROME
};

const SCHEMATIC: Style = Style {
    page: "#0d1117",
    card: "rgba(13,17,23,0.92)",
    border: "#30363d",
    radius: 4,
    line: "#30363d",
    name: "#c9d1d9",
    name_size: 12,
    role: "#8b949e",
    role_size: 10,
    label: Label::Code,
    font: MONO,
    mark: "rgba(139,148,158,0.3)",
    circle: Some(("rgba(48,54,61,0.3)", "#30363d")),
    has_bar: true,
    defs: r#"<pattern id="grid" width="20" height="20" patternUnits="userSpaceOnUse">
<path d="M 20 0 L 0 0 0 20" fill="none" stroke="rgba(48,54,61,0.25)" stroke-width="1"/></pattern>"#,
    behind: r##"<rect width="100%" height="100%" fill="url(#grid)"/>"##,
    ..MONOCHROME
};

impl Style {
    /// The one with this name, or the usual one.
    pub fn named(name: Option<&str>) -> &'static Self {
        match name {
            Some("monochrome") => &MONOCHROME,
            Some("nebula") => &NEBULA,
            Some("circuit") => &CIRCUIT,
            Some("schematic") => &SCHEMATIC,
            _ => &WARMTH,
        }
    }
}

enum Shown {
    Kind(&'static Kind),
    /// With those below as dots, and how many they are.
    Team(&'static Kind, Vec<&'static Kind>, usize),
    /// So many more.
    Rest,
}

struct Card {
    name: String,
    shown: Shown,
    below: Vec<Card>,
}

impl Card {
    fn dots(&self) -> &[&'static Kind] {
        match &self.shown {
            Shown::Team(_, dots, _) => dots,
            Shown::Kind(_) | Shown::Rest => &[],
        }
    }

    fn label(&self, style: Label) -> String {
        match (&self.shown, style) {
            (Shown::Rest, _) => String::new(),
            (Shown::Team(_, _, 1), _) => "×1 report".to_owned(),
            (Shown::Team(_, _, count), _) => format!("×{count} reports"),
            (Shown::Kind(kind), Label::Plain) => kind.label.to_owned(),
            (Shown::Kind(kind), Label::Capitals) => kind.label.to_uppercase(),
            (Shown::Kind(kind), Label::Code) => kind.code.to_owned(),
        }
    }
}

/// Who works for whom. Those who work for nobody that is there are under None.
struct Team<'a>(HashMap<Option<Uuid>, Vec<&'a Agent>>);

impl<'a> Team<'a> {
    fn of(agents: &'a [Agent]) -> Self {
        let is_there = |agent: &&Agent| agent.status != AgentStatus::Terminated;
        let ids: Vec<Uuid> = agents.iter().filter(is_there).map(|it| it.id).collect();
        let ids: std::collections::HashSet<Uuid> = ids.into_iter().collect();
        let mut team: HashMap<Option<Uuid>, Vec<&Agent>> = HashMap::new();
        for agent in agents.iter().filter(is_there) {
            let manager = agent.reports_to.filter(|manager| ids.contains(manager));
            team.entry(manager).or_default().push(agent);
        }
        Self(team)
    }

    fn below(&self, agent: Option<Uuid>) -> &[&'a Agent] {
        self.0.get(&agent).map_or(&[], Vec::as_slice)
    }

    /// All below, level by level. Who only works for each other is not there.
    fn all_below(&self, agent: Option<Uuid>) -> Vec<&'a Agent> {
        let mut all = self.below(agent).to_vec();
        let mut next = 0;
        while let Some(agent) = all.get(next) {
            next += 1;
            all.extend(self.below(Some(agent.id)));
        }
        all
    }

    /// From which level on teams are dots only. Level 0 is `top`.
    fn last_level(&self, top: Option<Uuid>) -> usize {
        let mut level = vec![top];
        for depth in 0..MOST_LEVELS {
            let wide = level.iter().map(|agent| self.below(*agent).len());
            let wide: usize = wide.map(|count| count.min(MOST_REPORTS + 1)).sum();
            if wide > MOST_SIDE_BY_SIDE {
                return depth;
            }
            let below = level.iter().flat_map(|agent| {
                let shown = self.below(*agent).iter().take(MOST_REPORTS);
                shown.map(|agent| Some(agent.id))
            });
            level = below.collect();
        }
        MOST_LEVELS
    }

    /// `levels` more are below, or all of them.
    fn card(&self, agent: Option<&Agent>, levels: Option<usize>) -> Card {
        let kind = agent.map_or(&COMPANY, kind_of);
        let name = agent.map_or("Organization", |agent| &agent.name);
        let name = name.chars().filter(|c| !c.is_control());
        let mut name: String = name.take(MOST_LETTERS + 1).collect();
        if name.chars().count() > MOST_LETTERS {
            name.pop();
            name.push('…');
        }
        let id = agent.map(|agent| agent.id);
        let team = self.below(id);
        let mut card = Card {
            name,
            shown: Shown::Kind(kind),
            below: Vec::new(),
        };
        if levels == Some(0) && !team.is_empty() {
            let all = self.all_below(id);
            let dots = all.iter().take(MOST_DOTS).map(|agent| kind_of(agent));
            card.shown = Shown::Team(kind, dots.collect(), all.len());
            return card;
        }
        let most = match levels {
            Some(_) => MOST_REPORTS,
            None => team.len(),
        };
        let below = team.iter().take(most);
        let below = below.map(|agent| self.card(Some(agent), levels.map(|levels| levels - 1)));
        card.below = below.collect();
        if team.len() > most {
            card.below.push(Card {
                name: format!("+{} more", team.len() - most),
                shown: Shown::Rest,
                below: Vec::new(),
            });
        }
        card
    }

    fn chart(&self) -> Card {
        let top = match self.below(None) {
            [only] => Some(*only),
            _ => None,
        };
        let is_all = self.all_below(None).len() <= MOST_AGENTS;
        let levels = (!is_all).then(|| self.last_level(top.map(|agent| agent.id)));
        self.card(top, levels)
    }
}

/// A card with its place.
struct Placed<'a> {
    card: &'a Card,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    /// Of all that is below it too.
    whole: f64,
    below: Vec<Placed<'a>>,
}

fn count(number: usize) -> f64 {
    u32::try_from(number).map_or(f64::MAX, f64::from)
}

fn dots_wide(dots: usize, step: f64) -> f64 {
    count(dots) * step - (step - DOT) + DOT_SPACE * 2.0
}

impl<'a> Placed<'a> {
    fn new(card: &'a Card, x: f64, y: f64) -> Self {
        let letters = |text: &str, size: f64| {
            count(text.chars().count()) * size * LETTER_WIDTH + CARD_SPACE * 2.0
        };
        let label = card.label(Label::Plain);
        let mut width = letters(&card.name, 14.0).max(letters(&label, 11.0));
        width = width.max(CARD_WIDTH);
        let mut height = CARD_HEIGHT;
        let dots = card.dots().len();
        if dots > 0 {
            width = width.max(dots_wide(dots.min(DOTS_IN_ROW), DOT_STEP));
            height += dots_wide(dots.div_ceil(DOTS_IN_ROW), DOT_STEP);
        }
        let mut below: Vec<Self> = Vec::new();
        let mut next = x;
        for card in &card.below {
            let placed = Self::new(card, next, y + height + GAP_Y);
            next += placed.whole + GAP_X;
            below.push(placed);
        }
        let whole = (next - GAP_X - x).max(width);
        let mut placed = Self {
            card,
            x: x + (whole - width) / 2.0,
            y,
            width,
            height,
            whole,
            below,
        };
        // Under a card that is wider than all below it they are in its middle.
        let free = whole - (next - GAP_X - x);
        if !placed.below.is_empty() && free > 0.0 {
            placed.below.iter_mut().for_each(|it| it.push(free / 2.0));
        }
        placed
    }

    fn push(&mut self, by: f64) {
        self.x += by;
        self.below.iter_mut().for_each(|below| below.push(by));
    }

    fn middle(&self) -> f64 {
        self.x + self.width / 2.0
    }

    fn bottom(&self) -> f64 {
        let own = self.y + self.height;
        self.below.iter().map(Self::bottom).fold(own, f64::max)
    }

    fn lines(&self, out: &mut String) -> std::fmt::Result {
        let (Some(first), Some(last)) = (self.below.first(), self.below.last()) else {
            return Ok(());
        };
        let (middle, bottom) = (self.middle(), self.y + self.height);
        let half = bottom + GAP_Y / 2.0;
        write!(out, "M{middle} {bottom}V{half}")?;
        let left = first.middle().min(middle);
        let right = last.middle().max(middle);
        write!(out, "M{left} {half}H{right}")?;
        for below in &self.below {
            write!(out, "M{} {half}V{}", below.middle(), below.y)?;
            below.lines(out)?;
        }
        Ok(())
    }

    fn draw(&self, style: &Style, out: &mut String) -> std::fmt::Result {
        let Style { radius, font, .. } = style;
        let (x, y, middle) = (self.x, self.y, self.middle());
        let (width, height) = (self.width, self.height);
        let mut name = String::new();
        escape(&self.card.name, &mut name);
        let place = format!(r#"x="{x}" y="{y}" width="{width}" height="{height}" rx="{radius}""#);
        let kind = match &self.card.shown {
            Shown::Kind(kind) | Shown::Team(kind, ..) => *kind,
            Shown::Rest => {
                return writeln!(
                    out,
                    r#"<rect {place} fill="{}" stroke="{}" stroke-dasharray="4,3"/>
<text x="{middle}" y="{}" text-anchor="middle" font-family="{font}" font-size="13" font-weight="600" fill="{}">{name}</text>"#,
                    style.page,
                    style.border,
                    y + height / 2.0 + 5.0,
                    style.role,
                );
            }
        };
        let head = style.head.filter(|_| std::ptr::eq(kind, &CEO));
        let (card, border) = head.unwrap_or((style.card, style.border));
        let shadow = match style.has_shadow {
            true => r##" filter="url(#shadow)""##,
            false => "",
        };
        writeln!(
            out,
            r#"<rect {place} fill="{card}" stroke="{border}"{shadow}/>"#
        )?;
        if style.has_bar {
            let accent = kind.accent;
            writeln!(
                out,
                r#"<rect x="{x}" y="{y}" width="{width}" height="2" fill="{accent}"/>"#
            )?;
        }
        let (circle, edge) = style.circle.unwrap_or((kind.light, "none"));
        let icon = y + 27.0;
        writeln!(
            out,
            r#"<circle cx="{middle}" cy="{icon}" r="{ICON_RADIUS}" fill="{circle}" stroke="{edge}"/>"#
        )?;
        let side = ICON_RADIUS * ICON_SCALE;
        let at = (middle - side / 2.0, icon - side / 2.0);
        let inner = kind.icon.strip_prefix("<svg ").unwrap_or_default();
        writeln!(
            out,
            r#"<svg x="{}" y="{}" width="{side}" height="{side}" {inner}"#,
            at.0, at.1
        )?;
        let label = self.card.label(style.label);
        let spacing = match style.label {
            Label::Plain => "0",
            Label::Capitals => "0.07em",
            Label::Code => "0.02em",
        };
        writeln!(
            out,
            r#"<text x="{middle}" y="{}" text-anchor="middle" font-family="{font}" font-size="{}" font-weight="600" fill="{}">{name}</text>
<text x="{middle}" y="{}" text-anchor="middle" font-family="{font}" font-size="{}" font-weight="500" letter-spacing="{spacing}" fill="{}">{label}</text>"#,
            y + 66.0,
            style.name_size,
            style.name,
            y + 82.0,
            style.role_size,
            style.role,
        )?;
        let dots = self.card.dots();
        for (row, dots) in dots.chunks(DOTS_IN_ROW).enumerate() {
            let cy = y + CARD_HEIGHT + DOT_SPACE + count(row) * DOT_STEP + DOT / 2.0;
            let in_row = self.card.dots().len().min(DOTS_IN_ROW);
            let start = middle - dots_wide(in_row, DOT_STEP) / 2.0 + DOT_SPACE + DOT / 2.0;
            for (column, dot) in dots.iter().enumerate() {
                let fill = match style.circle {
                    Some(_) => "rgba(255,255,255,0.1)",
                    None => dot.light,
                };
                let cx = start + count(column) * DOT_STEP;
                writeln!(
                    out,
                    r#"<circle cx="{cx}" cy="{cy}" r="{}" fill="{fill}" stroke="{}" stroke-width="0.5"/>"#,
                    DOT / 2.0,
                    style.border
                )?;
            }
        }
        self.below
            .iter()
            .try_for_each(|below| below.draw(style, out))
    }
}

/// The chart of these agents as SVG. All of it is made here but the names,
/// which are text in it.
pub(crate) fn chart_svg(agents: &[Agent], style: &Style) -> String {
    let chart = Team::of(agents).chart();
    let placed = Placed::new(&chart, EDGE, TOP);
    let (page_width, page_height) = (f64::from(WIDTH), f64::from(HEIGHT));
    let (width, height) = (EDGE + placed.whole + EDGE, placed.bottom() + EDGE);
    let scale = (page_width / width).min(page_height / height).min(1.0);
    let left = (page_width - width * scale) / 2.0;
    let top = (page_height - height * scale) / 2.0;
    let Style {
        page,
        mark,
        defs,
        behind,
        line,
        line_width,
        ..
    } = style;
    let mut lines = String::new();
    let mut cards = String::new();
    placed
        .lines(&mut lines)
        .and_then(|()| placed.draw(style, &mut cards))
        .expect("a String takes all that is written to it");
    let mark_left = WIDTH - 126;
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{HEIGHT}" viewBox="0 0 {WIDTH} {HEIGHT}">
<defs>{defs}</defs>
<rect width="100%" height="100%" fill="{page}" rx="6"/>
{behind}
<g transform="translate({mark_left}, 16)">
<path transform="scale(0.72)" stroke="{mark}" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" fill="none" d="m18 4-8.414 8.586a2 2 0 0 0 2.829 2.829l8.414-8.586a4 4 0 1 0-5.657-5.657l-8.379 8.551a6 6 0 1 0 8.485 8.485l8.379-8.551"/>
<text x="22" y="11.5" font-family="{SANS}" font-size="13" font-weight="600" fill="{mark}">Paperclip</text>
</g>
<g transform="translate({left}, {top}) scale({scale})">
<path fill="none" stroke="{line}" stroke-width="{line_width}" d="{lines}"/>
{cards}</g>
</svg>
"#
    )
}

/// The fonts of this computer, and which letters each has. They are read once:
/// a name can have letters of many fonts, or some that no font has.
struct Fonts {
    known: Arc<fontdb::Database>,
    letters: HashMap<fontdb::ID, Vec<RangeInclusive<u32>>>,
}

static FONTS: LazyLock<Fonts> = LazyLock::new(Fonts::read);

impl Fonts {
    fn read() -> Self {
        let mut fonts = fontdb::Database::new();
        fonts.load_system_fonts();
        choose_usual(&mut fonts);
        let ids: Vec<fontdb::ID> = fonts.faces().map(|face| face.id).collect();
        let letters = ids.into_iter().filter_map(|id| {
            let ranges = fonts.with_face_data(id, |data, index| {
                let font = skrifa::FontRef::from_index(data, index).ok()?;
                let letters = skrifa::charmap::Charmap::new(&font).mappings();
                Some(ranges_of(letters.map(|(letter, _)| letter).collect()))
            });
            Some((id, ranges??))
        });
        Self {
            letters: letters.collect(),
            known: Arc::new(fonts),
        }
    }

    fn has(&self, font: fontdb::ID, letter: char) -> bool {
        let letter = u32::from(letter);
        self.letters.get(&font).is_some_and(|ranges| {
            let after = ranges.partition_point(|range| *range.end() < letter);
            ranges
                .get(after)
                .is_some_and(|range| range.contains(&letter))
        })
    }

    /// The font for a letter that those of `used` lack: one that this picture
    /// has already, or else the one that looks most like the first of `used`.
    fn other(
        &self,
        letter: char,
        used: &[fontdb::ID],
        taken: &mut Vec<fontdb::ID>,
    ) -> Option<fontdb::ID> {
        let fits = |id: &fontdb::ID| !used.contains(id) && self.has(*id, letter);
        if let Some(font) = taken.iter().copied().find(fits) {
            return Some(font);
        }
        if taken.len() == MOST_FONTS {
            return None;
        }
        let usual = self.known.face(*used.first()?)?;
        let others = self.known.faces().filter(|face| fits(&face.id));
        let font = others.min_by_key(|face| {
            let weight = face.weight.0.abs_diff(usual.weight.0);
            (
                face.style != usual.style,
                weight,
                face.stretch != usual.stretch,
            )
        })?;
        taken.push(font.id);
        Some(font.id)
    }
}

/// These numbers, with those that follow each other as one.
fn ranges_of(mut letters: Vec<u32>) -> Vec<RangeInclusive<u32>> {
    letters.sort_unstable();
    let mut ranges: Vec<RangeInclusive<u32>> = Vec::new();
    for letter in letters {
        match ranges.last_mut() {
            Some(last) if letter <= last.end().saturating_add(1) => {
                *last = *last.start()..=letter;
            }
            _ => ranges.push(letter..=letter),
        }
    }
    ranges
}

/// Say what stands for `sans-serif` and `monospace`. Without a match for the
/// usual names a text would not be drawn at all.
fn choose_usual(fonts: &mut fontdb::Database) {
    let known = |fonts: &fontdb::Database, family: fontdb::Family| {
        let families = &[family];
        let query = fontdb::Query {
            families,
            ..fontdb::Query::default()
        };
        fonts.query(&query).is_some()
    };
    let first = |is_right: &dyn Fn(&fontdb::FaceInfo) -> bool| {
        let mut faces = fonts.faces().filter(|face| is_right(face));
        let family = faces.next().and_then(|face| face.families.first());
        family.map(|(name, _)| name.clone())
    };
    let sans = ["DejaVu Sans", "Liberation Sans", "Noto Sans", "Helvetica"];
    let mut sans = sans.map(str::to_owned).into_iter().chain(first(&|_| true));
    let sans = sans.find(|name| known(fonts, fontdb::Family::Name(name)));
    let mono = first(&|face| face.monospaced).or_else(|| sans.clone());
    if !known(fonts, fontdb::Family::SansSerif) {
        match sans {
            Some(name) => fonts.set_sans_serif_family(name),
            None => tracing::warn!("no fonts are installed, so org chart pictures have no names"),
        }
    }
    if let Some(name) = mono.filter(|_| !known(fonts, fontdb::Family::Monospace)) {
        fonts.set_monospace_family(name);
    }
}

/// A picture that [`chart_svg`] made, as PNG.
pub(crate) fn chart_png(svg: &str) -> Option<Vec<u8>> {
    let fonts = &*FONTS;
    let taken = Mutex::new(Vec::new());
    let options = usvg::Options {
        fontdb: fonts.known.clone(),
        font_resolver: usvg::FontResolver {
            select_fallback: Box::new(move |letter, used, _| {
                let mut taken = taken.lock().unwrap_or_else(PoisonError::into_inner);
                fonts.other(letter, used, &mut taken)
            }),
            ..usvg::FontResolver::default()
        },
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_str(svg, &options);
    let tree = tree.inspect_err(|err| tracing::error!(%err, "an org chart is no picture"));
    let mut picture = Pixmap::new(WIDTH, HEIGHT)?;
    resvg::render(&tree.ok()?, Transform::identity(), &mut picture.as_mut());
    encoded(&picture.take_demultiplied(), WIDTH, HEIGHT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agent(name: &str, role: &str, manager: Option<&Agent>) -> Agent {
        let now = "2026-12-25T00:00:00Z";
        serde_json::from_value(json!({
            "id": Uuid::new_v4(), "companyId": Uuid::nil(), "name": name, "role": role,
            "status": "idle", "reportsTo": manager.map(|manager| manager.id),
            "adapterType": "process", "budgetMonthlyCents": 0, "spentMonthlyCents": 0,
            "createdAt": now, "updatedAt": now,
        }))
        .unwrap()
    }

    fn team(top: Option<&Agent>, count: usize) -> Vec<Agent> {
        let names = (0..count).map(|number| format!("Agent {number}"));
        names.map(|name| agent(&name, "engineer", top)).collect()
    }

    /// Names with what is below them.
    fn told(card: &Card) -> String {
        let below: Vec<String> = card.below.iter().map(told).collect();
        let dots = match card.dots().len() {
            0 => String::new(),
            dots => format!(" {dots} {}", card.label(Label::Plain)),
        };
        match below.is_empty() {
            true => format!("{}{dots}", card.name),
            false => format!("{}{dots} [{}]", card.name, below.join(", ")),
        }
    }

    fn shown(agents: &[Agent]) -> String {
        told(&Team::of(agents).chart())
    }

    #[test]
    fn a_small_company_is_shown_whole() {
        assert_eq!(shown(&[]), "Organization");
        let ceo = agent("Ann", "ceo", None);
        let cto = agent("Bo", "cto", Some(&ceo));
        let mut gone = agent("Cy", "general", Some(&ceo));
        gone.status = AgentStatus::Terminated;
        let left = agent("Di", "qa", Some(&gone));
        let mut loops = agent("Ed", "pm", None);
        loops.reports_to = Some(loops.id);
        let all = [ceo.clone(), cto, gone, loops];
        assert_eq!(shown(&all), "Ann [Bo]");
        let all = [all.as_slice(), &[left]].concat();
        assert_eq!(shown(&all), "Organization [Ann [Bo], Di]");
        let nineteen = [vec![ceo.clone()], team(Some(&ceo), 19)].concat();
        assert_eq!(Team::of(&nineteen).chart().below.len(), 19);
    }

    #[test]
    fn a_large_company_is_shown_in_part() {
        let ceo = agent("Ann", "ceo", None);
        let mut all = [vec![ceo.clone()], team(Some(&ceo), 30)].concat();
        let six = "Agent 0, Agent 1, Agent 2, Agent 3, Agent 4, Agent 5";
        assert_eq!(shown(&all), format!("Ann [{six}, +24 more]"));
        // Two teams that are too wide together.
        let first = team(Some(&all[1]), 5);
        let second = team(Some(&all[2]), 5);
        let deep = team(Some(&first[0]), 100);
        all.extend([first, second, deep].concat());
        let parts = "Agent 0 80 ×105 reports, Agent 1 5 ×5 reports, Agent 2, Agent 3";
        let whole = format!("Ann [{parts}, Agent 4, Agent 5, +24 more]");
        assert_eq!(shown(&all), whole);
        assert_eq!(
            shown(&team(None, 500)),
            format!("Organization [{six}, +494 more]")
        );
        // A line that is longer than any picture.
        let mut line = vec![ceo];
        for _ in 0..5000 {
            line.push(agent("Bo", "general", line.last()));
        }
        assert!(shown(&line).contains(" 80 ×4990 reports"));
    }

    fn places<'a>(placed: &'a Placed<'a>, out: &mut Vec<&'a Placed<'a>>) {
        out.push(placed);
        placed.below.iter().for_each(|below| places(below, out));
    }

    #[test]
    fn no_card_is_on_another() {
        let ceo = agent(&"A long name ".repeat(4), "ceo", None);
        let mut all = [vec![ceo.clone()], team(Some(&ceo), 4)].concat();
        all.extend(team(Some(&all[2]), 3));
        all.push(agent("One", "cfo", Some(&all[4])));
        let chart = Team::of(&all).chart();
        let placed = Placed::new(&chart, 0.0, 0.0);
        let mut cards = Vec::new();
        places(&placed, &mut cards);
        assert_eq!(cards.len(), all.len());
        for (number, a) in cards.iter().enumerate() {
            assert!(a.x >= 0.0 && a.x + a.width <= placed.whole + 0.001);
            for b in &cards[number + 1..] {
                let is_beside = a.x + a.width <= b.x || b.x + b.width <= a.x;
                assert!(is_beside || a.y + a.height < b.y || b.y + b.height < a.y);
            }
        }
        // One below a wider card is in its middle.
        let one = [ceo.clone(), agent("One", "cfo", Some(&ceo))];
        let chart = Team::of(&one).chart();
        let placed = Placed::new(&chart, 0.0, 0.0);
        assert!((placed.middle() - placed.below[0].middle()).abs() < 0.001);
    }

    #[test]
    fn never_more_cards_than_there_is_room_for() {
        let cards = |all: &[Agent]| {
            let chart = Team::of(all).chart();
            let placed = Placed::new(&chart, 0.0, 0.0);
            let mut cards = Vec::new();
            places(&placed, &mut cards);
            cards.len()
        };
        let ceo = agent("Ann", "ceo", None);
        let two = team(Some(&ceo), 2);
        // Under the two are eight, and then nine.
        let all = |right: usize| {
            let left = team(Some(&two[0]), 4);
            let right = team(Some(&two[1]), right);
            let deep = team(Some(&left[0]), 14);
            [vec![ceo.clone()], two.clone(), left, right, deep].concat()
        };
        assert_eq!(cards(&all(4)), 1 + 2 + 8 + 7);
        assert_eq!(cards(&all(5)), 1 + 2);
        // Six on each level, and more levels than are shown.
        let mut all = vec![ceo.clone()];
        let mut above = team(Some(&ceo), 6);
        for _ in 0..15 {
            all.extend(above.clone());
            let next = |above: &Agent| team(Some(above), 1);
            above = above.iter().flat_map(next).collect();
        }
        assert_eq!(cards(&all), 1 + 6 * MOST_LEVELS);
    }

    #[test]
    fn names_are_drawn_with_few_fonts() {
        assert_eq!(ranges_of(vec![5, 1, 2, 3, 2, 9]), [1..=3, 5..=5, 9..=9]);
        let fonts = &*FONTS;
        let Some(usual) = fonts.known.faces().find(|face| fonts.has(face.id, 'A')) else {
            return;
        };
        let drawn = |name: &str| {
            let svg = chart_svg(&[agent(name, "general", None)], &MONOCHROME);
            chart_png(&svg).unwrap()
        };
        assert_ne!(drawn("Ann"), drawn("Bob"));
        // One that no font has.
        assert!(!drawn("Ann \u{10fffd}").is_empty());
        let mut taken = Vec::new();
        let lacks = |letter: &char| !fonts.known.faces().any(|face| fonts.has(face.id, *letter));
        if let Some(letter) = ('\u{10ff00}'..='\u{10fffd}').find(lacks) {
            assert_eq!(fonts.other(letter, &[usual.id], &mut taken), None);
        }
        for letter in ('\u{100}'..'\u{3000}').step_by(7) {
            if let Some(font) = fonts.other(letter, &[usual.id], &mut taken) {
                assert!(font != usual.id && fonts.has(font, letter));
            }
        }
        assert!(taken.len() <= MOST_FONTS);
    }

    #[test]
    fn each_style_makes_a_picture() {
        let ceo = agent("<script>&\"\u{1}\u{0}\u{ffff}\u{fffe}", "ceo", None);
        let mut all = [vec![ceo.clone()], team(Some(&ceo), 40)].concat();
        for role in ["cto", "cmo", "cfo", "qa", "designer", "devops", "general"] {
            all.push(agent(&"é漢".repeat(80), role, Some(&all[1])));
        }
        for name in ["monochrome", "nebula", "circuit", "warmth", "schematic"] {
            let style = Style::named(Some(name));
            for agents in [&all[..], &all[..8], &[]] {
                let svg = chart_svg(agents, style);
                assert!(!svg.contains("<script"), "{svg}");
                let tree = roxmltree::Document::parse(&svg).unwrap();
                let texts = tree.descendants().filter(|node| node.is_text());
                let head = texts
                    .filter(|text| text.text() == Some("<script>&\""))
                    .count();
                assert_eq!(head, usize::from(!agents.is_empty()));
                let png = chart_png(&svg).unwrap();
                let picture = image::load_from_memory(&png).unwrap().into_rgba8();
                assert_eq!(picture.dimensions(), (WIDTH, HEIGHT));
                assert_eq!(picture.get_pixel(640, 5).0[3], 255);
                let colors: std::collections::HashSet<_> = picture.pixels().collect();
                assert!(colors.len() > 20, "{name}: {}", colors.len());
            }
        }
    }
}
