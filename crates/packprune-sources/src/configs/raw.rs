//! The text scan of a config file no parser reads. It cannot tell keys, scalars or JSON objects apart, so it reads
//! every word that could be an id and applies every rule to it: the usages are a superset of those the file would
//! give once fixed, all quiet, so only those that match the pack show.

use std::collections::{HashMap, HashSet, VecDeque};

use packprune_graph::{Usage, UsageKind};
use packprune_pack::{ResourceId, RunCx};

use super::profile::Profile;
use crate::rules::{BLOCKS_ATLAS, Rule};

const REASON: &str = "unreadable config, read as text";
/// No id is longer than a path can be.
const MAX_WORD: usize = 4096;
/// A sprite pairs with the atlases named this many words around it: a MiniMessage tag or a JSON text component
/// writes them side by side.
const NEAR: usize = 8;
/// Atlases named after an `atlas` word pair with every sprite of the file, as a component may name its atlas far
/// from its sprite; past this many, only with the sprites near them.
const SHARED_ATLASES: usize = 16;

/// The distinct values a file read as text may hold: its usages grow with them, and packprune shares the memory of
/// the game server it runs beside.
pub(super) const MAX_VALUES: usize = 50_000;

/// The usages of a file read as text, each `(kind, id, atlas)` once, at the first line that gives it; `None` past
/// [`MAX_VALUES`].
pub(super) fn usages(
    bytes: &[u8],
    relative: &str,
    applicable: &[&Profile],
    cx: &RunCx,
) -> Option<Vec<Usage>> {
    let text = String::from_utf8_lossy(bytes);
    let mut scan = Scan::new(relative, applicable, cx);
    words(text.chars().lines_of(), &mut |line, word| {
        scan.word(line, word)
    })?;
    scan.end_pass();
    words(Decoded::new(text.chars()), &mut |line, word| {
        scan.word(line, word)
    })?;
    Some(scan.finish())
}

/// The rules of the profiles, once each, quiet, with the text components' and MiniMessage tags' font; sprites
/// are paired with their atlases apart.
fn rules(applicable: &[&Profile]) -> Vec<Rule> {
    let mut rules: Vec<Rule> = Vec::new();
    let all = applicable
        .iter()
        .flat_map(|p| &p.rules)
        .map(|r| r.usage.clone())
        .chain([Rule::simple(UsageKind::Font)]);
    for rule in all {
        let same = |r: &Rule| r.kind == rule.kind && r.atlas == rule.atlas && r.id == rule.id;
        // A rule without the namespace condition names every id the one with it names.
        if rules
            .iter()
            .any(|r| same(r) && (!r.namespaced || rule.namespaced))
        {
            continue;
        }
        rules.retain(|r| !(same(r) && r.namespaced));
        rules.push(Rule {
            quiet: true,
            ..rule
        });
    }
    rules
}

struct Scan<'a> {
    relative: &'a str,
    cx: &'a RunCx,
    rules: Vec<Rule>,
    /// The values the rules were applied to.
    values: HashSet<String>,
    seen: HashSet<(UsageKind, Box<str>, Option<ResourceId>)>,
    out: Vec<Usage>,
    word: usize,
    /// Words left in the window of sprites after `sprite`, of atlases after it (`<sprite:atlas:sprite>`), and of
    /// atlases after `atlas`; a window includes the word that opens it.
    sprite: usize,
    tag_atlas: usize,
    declaring: usize,
    /// The sprites and atlases of the last words, for the pairs written side by side.
    recent: VecDeque<Recent>,
    /// Each sprite with the first line that names it, and the atlases it was paired with.
    sprites: Vec<(usize, String)>,
    paired: HashMap<String, Vec<ResourceId>>,
    /// Atlases after an `atlas` word: every sprite pairs with the first of them.
    declared: Vec<ResourceId>,
}

struct Recent {
    word: usize,
    sprites: Vec<String>,
    atlases: Vec<ResourceId>,
}

impl<'a> Scan<'a> {
    fn new(relative: &'a str, applicable: &[&Profile], cx: &'a RunCx) -> Self {
        Self {
            relative,
            cx,
            rules: rules(applicable),
            values: HashSet::new(),
            seen: HashSet::new(),
            out: Vec::new(),
            word: 0,
            sprite: 0,
            tag_atlas: 0,
            declaring: 0,
            recent: VecDeque::new(),
            sprites: Vec::new(),
            paired: HashMap::new(),
            declared: Vec::new(),
        }
    }

    /// The values of a word: each of its `:`-separated parts, and each two adjacent parts. `None` once the file
    /// holds more than [`MAX_VALUES`].
    fn word(&mut self, line: usize, word: &str) -> Option<()> {
        let colons: Vec<usize> = std::iter::once(0)
            .chain(word.match_indices(':').map(|(at, _)| at + 1))
            .chain([word.len() + 1])
            .collect();
        let span = |from: usize, to: usize| &word[colons[from]..colons[to] - 1];
        let values: Vec<&str> = (0..colons.len() - 1)
            .map(|i| span(i, i + 1))
            .chain((0..colons.len().saturating_sub(2)).map(|i| span(i, i + 2)))
            .filter(|v| !v.is_empty() && !v.starts_with(':') && !v.ends_with(':'))
            .collect();
        let keyword = values
            .iter()
            .find(|p| p.eq_ignore_ascii_case("sprite") || p.eq_ignore_ascii_case("atlas"));
        self.contexts(
            line,
            keyword.map(|k| k.eq_ignore_ascii_case("sprite")),
            &values,
        );
        for value in values {
            if self.values.contains(value) {
                continue;
            }
            for i in 0..self.rules.len() {
                let usage =
                    self.rules[i].apply(value, self.location(line), Some(REASON.into()), self.cx);
                self.push(usage);
            }
            self.values.insert(value.to_owned());
            if self.values.len() > MAX_VALUES {
                return None;
            }
        }
        Some(())
    }

    /// Follows the `sprite` and `atlas` windows, and pairs each sprite in them with the atlases near it.
    fn contexts(&mut self, line: usize, sprite_keyword: Option<bool>, values: &[&str]) {
        self.word += 1;
        match sprite_keyword {
            Some(true) => {
                self.sprite = 4;
                self.tag_atlas = 3;
            }
            Some(false) => self.declaring = 3,
            None => {}
        }
        let mut recent = Recent {
            word: self.word,
            sprites: Vec::new(),
            atlases: Vec::new(),
        };
        for value in values {
            if self.sprite > 0 {
                recent.sprites.push((*value).to_owned());
            }
            if (self.tag_atlas > 0 || self.declaring > 0)
                && let Some(atlas) = ResourceId::parse(&self.cx.interner, value)
            {
                recent.atlases.push(atlas);
                if self.declaring > 0
                    && self.declared.len() < SHARED_ATLASES
                    && !self.declared.contains(&atlas)
                {
                    self.declared.push(atlas);
                }
            }
        }
        self.sprite = self.sprite.saturating_sub(1);
        self.tag_atlas = self.tag_atlas.saturating_sub(1);
        self.declaring = self.declaring.saturating_sub(1);
        while self
            .recent
            .front()
            .is_some_and(|r| r.word + NEAR < self.word)
        {
            self.recent.pop_front();
        }
        if recent.sprites.is_empty() && recent.atlases.is_empty() {
            return;
        }
        let mut pairs = Vec::new();
        for other in self.recent.iter().chain([&recent]) {
            pairs.extend(
                recent
                    .sprites
                    .iter()
                    .flat_map(|s| other.atlases.iter().map(move |a| (s, *a))),
            );
            pairs.extend(
                other
                    .sprites
                    .iter()
                    .flat_map(|s| recent.atlases.iter().map(move |a| (s, *a))),
            );
        }
        let pairs: Vec<(String, ResourceId)> =
            pairs.into_iter().map(|(s, a)| (s.clone(), a)).collect();
        for sprite in &recent.sprites {
            if !self.paired.contains_key(sprite) {
                self.paired.insert(sprite.clone(), Vec::new());
                self.sprites.push((line, sprite.clone()));
            }
        }
        for (sprite, atlas) in pairs {
            self.pair(line, &sprite, atlas);
        }
        self.recent.push_back(recent);
    }

    fn pair(&mut self, line: usize, sprite: &str, atlas: ResourceId) {
        let atlases = self.paired.entry(sprite.to_owned()).or_default();
        if atlases.contains(&atlas) {
            return;
        }
        atlases.push(atlas);
        let rule = Rule {
            atlas: Some(atlas),
            quiet: true,
            ..Rule::simple(UsageKind::Sprite)
        };
        let usage = rule.apply(sprite, self.location(line), Some(REASON.into()), self.cx);
        self.push(usage);
    }

    /// The next pass over the text pairs nothing with the last words of this one.
    fn end_pass(&mut self) {
        self.word += NEAR + 1;
        self.sprite = 0;
        self.tag_atlas = 0;
        self.declaring = 0;
        self.recent.clear();
    }

    fn location(&self, line: usize) -> String {
        format!("{}:{line}", self.relative)
    }

    fn push(&mut self, usage: Option<Usage>) {
        if let Some(usage) = usage
            && self
                .seen
                .insert((usage.kind, usage.id.0.clone(), usage.atlas))
        {
            self.out.push(usage);
        }
    }

    /// Every sprite also with the blocks atlas a component or tag defaults to, and with the atlases named after an
    /// `atlas` word anywhere, as a component may name its atlas far from its sprite.
    fn finish(mut self) -> Vec<Usage> {
        let blocks =
            ResourceId::parse(&self.cx.interner, BLOCKS_ATLAS).expect("the blocks atlas is an id");
        let shared: Vec<ResourceId> = [blocks].into_iter().chain(self.declared.clone()).collect();
        for (line, sprite) in std::mem::take(&mut self.sprites) {
            for &atlas in &shared {
                self.pair(line, &sprite, atlas);
            }
        }
        self.out
    }
}

/// Each run of id characters (letters of either case, digits, `_.-/:`) with its line; longer runs are no ids. Stops
/// at the first `None` from `each`.
fn words(
    chars: impl Iterator<Item = (char, usize)>,
    each: &mut dyn FnMut(usize, &str) -> Option<()>,
) -> Option<()> {
    let mut word = String::new();
    let mut start = 1;
    let mut long = false;
    for (c, line) in chars.chain([(' ', 0)]) {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/' | ':') {
            if word.is_empty() {
                start = line;
            }
            if word.len() < MAX_WORD {
                word.push(c);
            } else {
                long = true;
            }
        } else if !word.is_empty() {
            if !long {
                each(start, &word)?;
            }
            word.clear();
            long = false;
        }
    }
    Some(())
}

/// The characters of the text with their line.
trait Lines: Iterator<Item = char> + Sized {
    fn lines_of(self) -> LineChars<Self> {
        LineChars {
            chars: self,
            line: 1,
        }
    }
}

impl<I: Iterator<Item = char>> Lines for I {}

struct LineChars<I> {
    chars: I,
    line: usize,
}

impl<I: Iterator<Item = char>> Iterator for LineChars<I> {
    type Item = (char, usize);

    fn next(&mut self) -> Option<(char, usize)> {
        let c = self.chars.next()?;
        let line = self.line;
        if c == '\n' {
            self.line += 1;
        }
        Some((c, line))
    }
}

/// The text with its escapes decoded as properties, JSON and YAML strings decode them: `\uXXXX`, `\xXX`,
/// `\UXXXXXXXX` give their character, `\n`, `\t` and the like a space, `\` with another character that character,
/// and `\` at the end of a line joins the next one without its leading blanks.
struct Decoded<I: Iterator<Item = char>> {
    chars: std::iter::Peekable<LineChars<I>>,
}

impl<I: Iterator<Item = char>> Decoded<I> {
    fn new(chars: I) -> Self {
        Self {
            chars: chars.lines_of().peekable(),
        }
    }

    fn hex(&mut self, digits: usize, line: usize) -> (char, usize) {
        let mut value = 0u32;
        for _ in 0..digits {
            match self.chars.peek().and_then(|(c, _)| c.to_digit(16)) {
                Some(digit) => {
                    value = value * 16 + digit;
                    self.chars.next();
                }
                None => return (' ', line),
            }
        }
        (char::from_u32(value).unwrap_or(' '), line)
    }
}

impl<I: Iterator<Item = char>> Iterator for Decoded<I> {
    type Item = (char, usize);

    fn next(&mut self) -> Option<(char, usize)> {
        let (c, line) = self.chars.next()?;
        if c != '\\' {
            return Some((c, line));
        }
        let Some((escaped, _)) = self.chars.next() else {
            return Some((' ', line));
        };
        Some(match escaped {
            '\r' | '\n' => {
                if escaped == '\r' && self.chars.peek().is_some_and(|(c, _)| *c == '\n') {
                    self.chars.next();
                }
                while self
                    .chars
                    .peek()
                    .is_some_and(|(c, _)| matches!(c, ' ' | '\t' | '\x0c'))
                {
                    self.chars.next();
                }
                return self.next();
            }
            'u' => self.hex(4, line),
            'x' => self.hex(2, line),
            'U' => self.hex(8, line),
            'n' | 't' | 'r' | 'b' | 'f' | '0' | 'a' | 'v' | 'e' => (' ', line),
            other => (other, line),
        })
    }
}
