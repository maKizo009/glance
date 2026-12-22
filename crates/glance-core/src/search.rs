use crate::arena::TreeArena;
use crate::model::{ControlRole, NodeId, NodeSource, Rect};
use compact_str::CompactString;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone)]
pub struct FindOptions {
    pub query: String,
    pub role: Option<ControlRole>,
    pub interactive_only: bool,
    pub limit: usize,
}

impl Default for FindOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            role: None,
            interactive_only: false,
            limit: 10,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FindMatch {
    pub id: NodeId,
    pub score: u32,
    pub role: ControlRole,
    pub source: NodeSource,
    pub name: CompactString,
    pub value: Option<CompactString>,
    pub rect: Rect,
}

/// Strips Unicode combining marks (e.g. `"Configurações"` -> `"Configuracoes"`).
pub fn strip_diacritics(s: &str) -> String {
    s.nfd()
        .filter(|&c| !is_combining_mark(c))
        .collect()
}

#[inline]
fn is_combining_mark(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

pub struct FuzzyFinder {
    matcher: Matcher,
    utf32_buf: Vec<char>,
}

impl Default for FuzzyFinder {
    fn default() -> Self {
        Self::new()
    }
}

impl FuzzyFinder {
    pub fn new() -> Self {
        Self {
            matcher: Matcher::new(Config::DEFAULT),
            utf32_buf: Vec::with_capacity(256),
        }
    }

    pub fn find(&mut self, arena: &TreeArena, opts: &FindOptions) -> Vec<FindMatch> {
        let norm_query = strip_diacritics(opts.query.trim());
        let pattern = if norm_query.is_empty() {
            None
        } else {
            Some(Pattern::parse(
                &norm_query,
                CaseMatching::Ignore,
                Normalization::Smart,
            ))
        };

        let mut results: Vec<FindMatch> = Vec::new();
        let mut candidate = String::with_capacity(128);

        for node in &arena.nodes {
            if let Some(req_role) = opts.role
                && node.role != req_role
            {
                continue;
            }
            if opts.interactive_only && !node.is_interactive() {
                continue;
            }

            let score = match &pattern {
                None => {
                    if node.is_interactive() { 100 } else { 50 }
                }
                Some(pat) => {
                    candidate.clear();
                    if !node.name.is_empty() {
                        candidate.push_str(&strip_diacritics(&node.name));
                    }
                    if let Some(ref v) = node.value
                        && !v.is_empty()
                    {
                        if !candidate.is_empty() {
                            candidate.push(' ');
                        }
                        candidate.push_str(&strip_diacritics(v));
                    }
                    if !node.automation_id.is_empty() {
                        if !candidate.is_empty() {
                            candidate.push(' ');
                        }
                        candidate.push_str(&node.automation_id);
                    }
                    if candidate.is_empty() {
                        continue;
                    }
                    self.utf32_buf.clear();
                    let haystack = Utf32Str::new(&candidate, &mut self.utf32_buf);
                    let Some(mut s) = pat.score(haystack, &mut self.matcher) else {
                        continue;
                    };
                    if node.is_interactive() {
                        s = s.saturating_add(16);
                    }
                    s
                }
            };

            results.push(FindMatch {
                id: node.id,
                score,
                role: node.role,
                source: node.source,
                name: node.name.clone(),
                value: node.value.clone(),
                rect: node.rect,
            });
        }

        results.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
        results.truncate(opts.limit.max(1));
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::{PruneOptions, StableIdRegistry};
    use crate::model::{PatternFlags, RawNode};

    #[test]
    fn finds_accented_portuguese_labels_fuzzily() {
        let win = Rect::new(0, 0, 800, 600);
        let mut b1 = RawNode::uia(Some(0), ControlRole::Button, "Configurações", Rect::new(10, 10, 120, 30));
        b1.patterns = PatternFlags::INVOKE;
        let mut b2 = RawNode::uia(Some(0), ControlRole::Button, "Salvar como...", Rect::new(10, 50, 120, 30));
        b2.patterns = PatternFlags::INVOKE;
        let raw = vec![RawNode::uia(None, ControlRole::Window, "Win", win), b1, b2];

        let mut reg = StableIdRegistry::new();
        let arena = TreeArena::build_pruned(&raw, win, 1, PruneOptions::default(), &mut reg);
        let mut finder = FuzzyFinder::new();

        let hits = finder.find(
            &arena,
            &FindOptions {
                query: "configuracoes".into(),
                ..Default::default()
            },
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name.as_str(), "Configurações");

        let hits2 = finder.find(
            &arena,
            &FindOptions {
                query: "salvar".into(),
                ..Default::default()
            },
        );
        assert_eq!(hits2[0].name.as_str(), "Salvar como...");
    }
}
