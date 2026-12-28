use std::borrow::Borrow;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::num::NonZero;
use std::path::Path;

/// The best N matches, ordered by descending score and then ascending path.
/// A tuple of (relative path, root) breaks ties across search roots.
#[derive(Clone)]
pub struct TopMatches<P> {
    limit: NonZero<usize>,
    total: usize,
    best: BinaryHeap<(Reverse<u32>, P)>,
}

impl<P: Ord> TopMatches<P> {
    pub fn new(limit: NonZero<usize>) -> Self {
        Self {
            limit,
            total: 0,
            best: BinaryHeap::new(),
        }
    }

    /// Only copy the path if it makes the cut.
    pub fn push<Q>(&mut self, score: u32, path: &Q)
    where
        Q: Ord + ToOwned<Owned = P> + ?Sized,
        P: Borrow<Q>,
    {
        self.total = self.total.saturating_add(1);
        let score = Reverse(score);
        // The greatest element is the worst retained match.
        if self.best.len() < self.limit.get() {
            self.best.push((score, path.to_owned()));
        } else if let Some(mut worst) = self.best.peek_mut()
            && (score, path) < (worst.0, worst.1.borrow())
        {
            *worst = (score, path.to_owned());
        }
    }

    pub fn total(&self) -> usize {
        self.total
    }

    pub fn into_sorted(self) -> impl Iterator<Item = (u32, P)> {
        self.best
            .into_sorted_vec()
            .into_iter()
            .map(|(Reverse(score), path)| (score, path))
    }
}

fn basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

/// Returns the final path component for a matched path, falling back to the full path.
pub fn file_name_from_path(path: &str) -> String {
    basename(path).to_owned()
}

/// A case-insensitive subsequence query prepared once for a whole file search.
pub struct FuzzyQuery {
    needles: Vec<char>,
    len: usize,
    lower: String,
    normalized: String,
}

impl FuzzyQuery {
    pub fn new(query: &str) -> Self {
        let chars = query.chars().filter(|ch| !ch.is_whitespace());
        Self {
            // Count original characters separately: a lowercase mapping may expand.
            len: chars.clone().count(),
            needles: chars.flat_map(char::to_lowercase).collect(),
            lower: query.to_lowercase(),
            normalized: normalize(query),
        }
    }

    /// Greedy character offsets. Only the displayed matches need a vector of them.
    pub(crate) fn indices(&self, path: &str) -> impl Iterator<Item = u32> {
        let mut chars = path.chars().enumerate();
        self.needles.iter().map_while(move |&needle| {
            chars
                .find(|&(_, ch)| {
                    if ch.is_ascii() {
                        ch.to_ascii_lowercase() == needle
                    } else {
                        ch.to_lowercase().any(|lower| lower == needle)
                    }
                })
                .map(|(idx, _)| idx as u32)
        })
    }

    pub fn score(&self, path: &str) -> Option<u32> {
        let mut indices = self.indices(path);
        let first = indices.next()?;
        let mut last = first;
        let mut count = 1;
        for index in indices {
            last = index;
            count += 1;
        }
        if count != self.len {
            return None;
        }
        let span = last.saturating_sub(first).saturating_add(1);
        let mut score = 10_000u32
            .saturating_sub(span)
            .saturating_sub(path.len() as u32);
        let mut lower = path.to_lowercase();
        let exact = lower.contains(&self.lower);
        if exact {
            score += 50_000;
        }
        if !self.normalized.is_empty() {
            let name = basename(path);
            // A contiguous ASCII alphanumeric hit survives normalization.
            let direct = exact && self.lower == self.normalized && path.is_ascii();
            if (direct && basename(&lower).contains(&self.lower))
                || normalize(name).contains(&self.normalized)
            {
                // A basename hit always earns both the path and basename bonuses.
                score += 40_000 + 20_000;
            } else if name.len() != path.len() {
                if direct {
                    return Some(score + 40_000);
                } else if path.is_ascii() {
                    lower.retain(|ch| ch.is_ascii_alphanumeric());
                } else {
                    lower = normalize(path);
                }
                if lower.contains(&self.normalized) {
                    score += 40_000;
                }
            }
        }
        Some(score)
    }
}

pub fn fuzzy_subsequence_score(query: &str, haystack: &str) -> Option<u32> {
    FuzzyQuery::new(query).score(haystack)
}

fn normalize(text: &str) -> String {
    if text.is_ascii() {
        let mut normalized = text.to_ascii_lowercase();
        normalized.retain(|ch| ch.is_ascii_alphanumeric());
        return normalized;
    }
    text.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
