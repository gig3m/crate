//! A lazy index for one immutable library snapshot. Only ranked matches
//! become SearchHits, so typing doesn't clone the library or its artwork.
use crate::plex::{Album, SearchHit};
use std::collections::HashSet;

// Canonical decomposition handles precomposed and combining accents alike.
// Keep marks outside the common accent block (e.g. Indic vowel signs).
pub(crate) fn fold(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.to_lowercase().nfd().filter(|c| !matches!(c, '\u{300}'..='\u{36f}')).collect()
}

struct Entry {
    album: usize,
    name: String,
}

#[derive(Default)]
pub(super) struct Index {
    artists: Vec<Entry>,
    albums: Vec<Entry>,
}

impl Index {
    pub(super) fn build(albums: &[Album]) -> Self {
        let mut index = Self::default();
        let mut artists = HashSet::new();
        let mut keys = HashSet::new();
        for (album, a) in albums.iter().enumerate() {
            if !a.artist_key.is_empty() && !a.artist.is_empty() && artists.insert(&a.artist_key) {
                index.artists.push(Entry { album, name: fold(&a.artist) });
            }
            if !a.rating_key.is_empty() && !a.title.is_empty() && keys.insert(&a.rating_key) {
                index.albums.push(Entry { album, name: fold(&a.title) });
            }
        }
        index
    }

    pub(super) fn find(&self, albums: &[Album], query: &str, artists_only: bool) -> Vec<SearchHit> {
        let query = fold(query);
        let mut hits = Vec::new();
        for (artist, entries) in [(true, &self.artists), (false, &self.albums)] {
            if artists_only && !artist {
                break;
            }
            // One top hit plus up to twelve rows per scope.
            let candidates = entries.iter().map(|e| (e.name.as_str(), e.album));
            for ix in best_matches(candidates, &query, 13) {
                let a = &albums[ix];
                hits.push(if artist {
                    SearchHit {
                        kind: "artist".into(),
                        rating_key: a.artist_key.clone(),
                        title: a.artist.clone(),
                        subtitle: "Artist".into(),
                        parent_key: String::new(),
                        thumb: String::new(),
                    }
                } else {
                    SearchHit {
                        kind: "album".into(),
                        rating_key: a.rating_key.clone(),
                        title: a.title.clone(),
                        subtitle: format!("Album · {}", a.artist),
                        parent_key: a.artist_key.clone(),
                        thumb: a.thumb.clone(),
                    }
                });
            }
        }
        hits
    }
}

/// Stable within each rank. Once a rank has filled the result window,
/// later ties and worse matches cannot displace anything in it.
pub(crate) fn best_matches<'a, T>(
    candidates: impl Iterator<Item = (&'a str, T)>,
    query: &str,
    limit: usize,
) -> impl Iterator<Item = T> {
    let mut buckets: [Vec<T>; 4] = Default::default();
    if limit > 0 && !query.trim().is_empty() {
        let mut max_rank = if query.chars().nth(3).is_some() { 3 } else { 2 };
        for (name, value) in candidates {
            let Some(rank) = rank_up_to(name, query, max_rank) else { continue };
            buckets[rank].push(value);
            if buckets[rank].len() == limit {
                if rank == 0 { break; }
                max_rank = rank - 1;
            }
        }
    }
    buckets.into_iter().flatten().take(limit)
}

// Exact titles, prefixes, substrings, then a single typo in a name or word.
// Short queries use literal matching to avoid swamping real results.
pub(crate) fn rank(name: &str, query: &str) -> Option<usize> {
    if query.trim().is_empty() { return None; }
    rank_up_to(name, query, if query.chars().nth(3).is_some() { 3 } else { 2 })
}

fn rank_up_to(name: &str, query: &str, max_rank: usize) -> Option<usize> {
    // Match the library’s article-insensitive ordering without losing
    // literal searches for "the" itself.
    let bare = name.strip_prefix("the ").unwrap_or(name);
    if name == query || bare == query {
        Some(0)
    } else if max_rank >= 1 && (name.starts_with(query) || bare.starts_with(query)) {
        Some(1)
    } else if max_rank >= 2 && name.contains(query) {
        Some(2)
    } else if max_rank >= 3
        && (one_edit(name, query) || word_match(name, query))
    {
        Some(3)
    } else {
        None
    }
}

// Try consecutive words without allocating a vector per catalog entry.
fn word_match(name: &str, query: &str) -> bool {
    let mut terms = query.split_whitespace();
    let Some(first) = terms.next() else { return false };
    let matches = |word: &str, term: &str| word == term || (term.chars().nth(3).is_some() && one_edit(word, term));
    let mut words = name.split_whitespace();
    while let Some(word) = words.next() {
        if matches(word, first) {
            let mut rest = words.clone();
            if terms.clone().all(|term| rest.next().is_some_and(|w| matches(w, term))) {
                return true;
            }
        }
    }
    false
}

// Reject impossible UTF-8 byte lengths before comparing Unicode scalars.
// At the first mismatch try insertion, deletion, substitution or a swap.
fn one_edit(a: &str, b: &str) -> bool {
    if a.len().abs_diff(b.len()) > 4 {
        return false;
    }
    let (mut a, mut b) = (a.chars(), b.chars());
    loop {
        let (left, right) = (a.next(), b.next());
        if left == right {
            if left.is_none() {
                return true;
            }
            continue;
        }
        let (x, y) = (a.as_str(), b.as_str());
        return x == y
            || left.is_some_and(|c| y.strip_prefix(c) == Some(x))
            || right.is_some_and(|c| x.strip_prefix(c) == Some(y))
            || (left.is_some() && right.is_some() && a.next() == right && b.next() == left && a.as_str() == b.as_str());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(i: usize) -> Album {
        Album {
            added_at: 0,
            rating_key: i.to_string(),
            artist_key: format!("a{}", i / 5),
            title: format!("Record number {i}"),
            artist: format!("Band {}", i / 5),
            year: String::new(),
            thumb: format!("cover{i}"),
        }
    }

    #[test]
    fn accents_and_multiple_typos_preserve_literal_priority() {
        assert_eq!(fold("BÉYONCÉ"), fold("Beyonce\u{301}"));
        assert_eq!(rank(&fold("Sigur Rós"), &fold("sigur ros")), Some(0));
        assert_eq!(rank("the dark side of the moon", "drak sied"), Some(3));
        assert_eq!(rank("the dark side of the moon", "dark side"), Some(1));
        assert_eq!(rank("the dark side of the moon", "drak moon"), None);
        assert_eq!(rank("the dark side of the moon", "sied on"), None);
        assert_eq!(rank("anything", &fold("\u{301}")), None);
    }

    #[test]
    fn matches_one_typo_including_unicode_and_swaps() {
        for q in ["bjork", "björkk", "bjórk", "björ", "bjrk", "bjørk", "björk", "bjrök"] {
            assert!(rank("björk", q).is_some(), "{q}");
        }
        assert_eq!(rank("the beatles", "beatels"), Some(3));
        assert_eq!(rank("the beatles", "batels"), None);
        assert_eq!(rank("dog", "dig"), None);
        assert_eq!(rank("αβγδ", "αγβδ"), Some(3));
    }

    #[test]
    fn bounded_matches_agree_with_a_stable_sort_even_when_best_hits_arrive_last() {
        let names = ["unrelated", "raod", "the rode", "a road", "on road", "roadway", "the roads",
            "the road", "road", "road", "road trip", "the road", "árbol", "αβγδ"];
        for q in ["road", "ro", "the", "road trip", "αγβδ", "árbol", " ", "missing"] {
            let mut all: Vec<_> = names.iter().enumerate().filter_map(|(i, name)| Some((rank(name, q)?, i))).collect();
            all.sort_by_key(|&(rank, _)| rank);
            for limit in 0..=names.len() {
                let hits = best_matches(names.iter().enumerate().map(|(i, &name)| (name, i)), q, limit);
                assert!(hits.eq(all.iter().take(limit).map(|&(_, i)| i)), "{q:?}, limit {limit}");
            }
        }
    }

    #[test]
    fn unique_artists_distinct_editions_and_bounded_results() {
        let mut albums: Vec<_> = (0..100).map(album).collect();
        albums[99].title = "Record".into();
        albums[98].title = "Record".into();
        albums.push(albums[99].clone());
        let index = Index::build(&albums);
        let hits = index.find(&albums, "RECORD", false);
        assert_eq!(hits.len(), 13);
        assert_eq!((&hits[0].rating_key[..], &hits[1].rating_key[..]), ("98", "99"));
        assert!(index.find(&albums, "record", true).is_empty());
        let artists = index.find(&albums, "Band", true);
        assert_eq!(artists.len(), 13);
        assert_eq!(artists[1].rating_key, "a1");
    }

    #[test]
    #[ignore = "synthetic release-mode search benchmark"]
    fn bench_catalog_search() {
        use std::time::Instant;
        let albums: Vec<_> = (0..50_000).map(album).collect();
        let now = Instant::now();
        let index = Index::build(&albums);
        eprintln!("50,000 albums + 10,000 artists: index {:?}", now.elapsed());
        for q in ["r", "band 1999", "record number 49999", "recrod", "no match"] {
            let mut times = Vec::new();
            for _ in 0..31 {
                let now = Instant::now();
                std::hint::black_box(index.find(&albums, q, false));
                times.push(now.elapsed());
            }
            times.sort();
            eprintln!("{q:?} median {:?} p95 {:?}", times[15], times[29]);
        }
    }
}
