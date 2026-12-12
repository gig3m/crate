//! A lazy index for one immutable library snapshot. Only ranked matches
//! become SearchHits, so typing doesn't clone the library or its artwork.
use crate::plex::{Album, SearchHit};
use std::collections::HashSet;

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
                index.artists.push(Entry { album, name: a.artist.to_lowercase() });
            }
            if !a.rating_key.is_empty() && !a.title.is_empty() && keys.insert(&a.rating_key) {
                index.albums.push(Entry { album, name: a.title.to_lowercase() });
            }
        }
        index
    }

    pub(super) fn find(&self, albums: &[Album], query: &str, artists_only: bool) -> Vec<SearchHit> {
        let query = query.to_lowercase();
        let mut hits = Vec::new();
        for (artist, entries) in [(true, &self.artists), (false, &self.albums)] {
            if artists_only && !artist {
                break;
            }
            // One top hit plus up to twelve rows per scope. Bound memory
            // even for a single character matching most of the catalog.
            let mut buckets: [Vec<usize>; 4] = Default::default();
            for entry in entries {
                if let Some(rank) = rank(&entry.name, &query) {
                    let bucket = &mut buckets[rank];
                    if bucket.len() < 13 {
                        bucket.push(entry.album);
                    }
                }
            }
            for ix in buckets.into_iter().flatten().take(13) {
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

// Exact titles, prefixes, substrings, then a single typo in a name or word.
// Short queries use literal matching to avoid swamping real results.
pub(super) fn rank(name: &str, query: &str) -> Option<usize> {
    // Match the library’s article-insensitive ordering without losing
    // literal searches for "the" itself.
    let bare = name.strip_prefix("the ").unwrap_or(name);
    if name == query || bare == query {
        Some(0)
    } else if name.starts_with(query) || bare.starts_with(query) {
        Some(1)
    } else if name.contains(query) {
        Some(2)
    } else if query.chars().nth(3).is_some()
        && (one_edit(name, query) || name.split_whitespace().any(|word| one_edit(word, query)))
    {
        Some(3)
    } else {
        None
    }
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
            rating_key: i.to_string(),
            artist_key: format!("a{}", i / 5),
            title: format!("Record number {i}"),
            artist: format!("Band {}", i / 5),
            year: String::new(),
            thumb: format!("cover{i}"),
        }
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
