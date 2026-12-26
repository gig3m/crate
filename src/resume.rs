//! Resume where you left off: the queue, the track and the position are
//! saved when a track starts, on pause and on quit, and come back paused at
//! the next launch (Play picks up from the saved position).

use std::borrow::Cow;

use gpui::Context;
use serde::{Deserialize, Serialize};

use crate::{Crate, plex::Track};

#[derive(Serialize, Deserialize)]
pub(crate) struct Saved<'a> {
    context: String,
    context_key: Option<String>,
    tracks: Cow<'a, [Track]>,
    idx: usize,
    elapsed_ms: u64,
    /// The station a radio queue refills from.
    refill: Option<String>,
    // Keep the key list readable by earlier versions. A separate permutation
    // disambiguates repeated entries once the user moves or shuffles tracks.
    orig_order: Vec<Cow<'a, str>>,
    #[serde(default, deserialize_with = "read_indices", skip_serializing_if = "Option::is_none")]
    orig_indices: Option<Cow<'a, [usize]>>,
    #[serde(default)]
    shuffle: bool,
}

// Consume the whole optional field before decoding it. An invalid element
// must not prevent the rest of a valid queue from being restored or imported.
fn read_indices<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Cow<'static, [usize]>>, D::Error> {
    let raw = Box::<serde_json::value::RawValue>::deserialize(d)?;
    Ok(serde_json::from_str(raw.get()).ok().map(Cow::Owned))
}

impl<'a> Saved<'a> {
    fn snapshot(n: &'a crate::Now, shuffle: bool) -> Self {
        Self {
            context: n.context.clone(),
            context_key: n.context_key.clone(),
            tracks: Cow::Borrowed(&n.tracks),
            idx: n.idx.min(n.tracks.len() - 1),
            elapsed_ms: if n.finished { 0 } else { n.elapsed_ms },
            refill: n.refill.clone(),
            orig_order: n.orig_order.iter().map(|&i| Cow::Borrowed(n.tracks[i].rating_key.as_str())).collect(),
            orig_indices: (!n.orig_order.iter().copied().eq(0..n.tracks.len())).then_some(Cow::Borrowed(&n.orig_order)),
            shuffle,
        }
    }

    /// Only trust a complete permutation matching the keys. Older files
    /// identify songs by key alone, so match repeated keys in queue order.
    fn order(&self) -> Vec<usize> {
        let len = self.tracks.len();
        let mut used = vec![false; len];
        if let Some(indices) = &self.orig_indices
            && indices.len() == len && self.orig_order.len() == len
            && indices.iter().zip(&self.orig_order).all(|(&i, key)| {
                i < len && self.tracks[i].rating_key == *key && !std::mem::replace(&mut used[i], true)
            })
        {
            return indices.to_vec();
        }
        if self.orig_order.iter().map(|k| k.as_ref()).eq(self.tracks.iter().map(|t| t.rating_key.as_str())) {
            return (0..len).collect();
        }
        used.fill(false);
        let mut slots = std::collections::HashMap::<&str, Vec<usize>>::new();
        for (i, track) in self.tracks.iter().enumerate().rev() {
            slots.entry(&track.rating_key).or_default().push(i);
        }
        let mut order = Vec::with_capacity(len);
        for key in &self.orig_order {
            if let Some(i) = slots.get_mut(key.as_ref()).and_then(Vec::pop) {
                used[i] = true;
                order.push(i);
            }
        }
        // A damaged key list must never drop tracks or produce invalid indices.
        order.extend((0..len).filter(|&i| !used[i]));
        order
    }
}

/// Off for test runs that set CRATE_NO_RESUME (they mustn't read or
/// overwrite the real resume point).
fn enabled() -> bool {
    std::env::var_os("CRATE_NO_RESUME").is_none()
}

fn path() -> std::path::PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config"));
    base.join("crate/libraries").join(crate::account::scope()).join("resume.json")
}

impl Crate {
    pub(crate) fn save_resume(&self) {
        if !enabled() {
            return;
        }
        let Some(n) = self.playback.now.as_ref() else { return };
        if n.tracks.is_empty() {
            return;
        }
        let saved = Saved::snapshot(n, self.playback.shuffle);
        let p = path();
        let res = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(p.parent().unwrap_or(std::path::Path::new(".")))?;
            let tmp = p.with_extension(format!("tmp{}", std::process::id()));
            std::fs::write(&tmp, serde_json::to_vec(&saved)?)?;
            std::fs::rename(tmp, &p)
        })();
        if let Err(e) = res {
            eprintln!("[resume] couldn't save: {e}");
        }
    }

    /// At launch: the last queue, paused where it was left.
    pub(crate) fn restore_resume(&mut self, cx: &mut Context<Self>) {
        if self.playback.now.is_some() || !enabled() {
            return;
        }
        let Ok(bytes) = std::fs::read(path()) else { return };
        let Ok(s) = serde_json::from_slice::<Saved>(&bytes) else { return };
        if s.tracks.is_empty() {
            return;
        }
        let idx = s.idx.min(s.tracks.len() - 1);
        // Left in the last seconds of a track: start it from the top rather
        // than seeking to (or past) its end.
        let len = s.tracks[idx].duration_ms;
        let elapsed = if len > 0 && s.elapsed_ms.saturating_add(5000) >= len { 0 } else { s.elapsed_ms };
        self.playback.shuffle = s.shuffle;
        let _ = self.mpris.send(crate::mpris::Update::Modes { shuffle: self.playback.shuffle, repeat: self.playback.repeat });
        self.playback.queue_seq += 1;
        // A mix's queue: give back its page (the queue as its batch), so
        // "Playing from" still opens it.
        if let Some(id) = s.context_key.as_deref().and_then(|k| k.strip_prefix("mix:"))
            && let Some(source) = crate::mix::MixSource::from_id(id)
        {
            self.mixes.entry(id.to_string()).or_insert_with(|| crate::mix::MixPage {
                title: s.context.clone(),
                desc: String::new(),
                source,
                station: s.refill.clone(),
                tracks: Some(s.tracks.to_vec()),
                error: None,
                load_gen: 0,
            });
        }
        let order = s.order();
        self.playback.now = Some(crate::Now::restored(s.context, s.context_key, s.tracks.into_owned(), idx, elapsed, s.refill, order, self.playback.queue_seq));
        self.request_queue_art();
        // Loudness for leveling, fetched in the background like any queue's.
        if self.leveling != crate::theme::Leveling::Off {
            self.fill_queue_gains(idx, cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_snapshot_round_trips_and_accepts_older_queues() {
        let old = br#"{"context":"Mix","tracks":[{"rating_key":"a"},{"rating_key":"b"}],"idx":1,"elapsed_ms":42,"orig_order":["b","a"]}"#;
        let saved: Saved = serde_json::from_slice(old).unwrap();
        assert!(!saved.shuffle);
        let order = saved.order();
        assert_eq!(order, [1, 0]);
        let now = crate::Now::restored(saved.context, None, saved.tracks.into_owned(), saved.idx, saved.elapsed_ms, None, order, 1);
        let bytes = serde_json::to_vec(&Saved::snapshot(&now, true)).unwrap();
        let restored: Saved = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(restored.tracks[restored.idx].rating_key, "b");
        assert_eq!(restored.orig_order, ["b", "a"]);
        assert_eq!(restored.order(), [1, 0]);
        assert_eq!(restored.elapsed_ms, 42);
        assert!(restored.shuffle);
    }

    #[test]
    fn deeply_nested_optional_metadata_cannot_hide_a_valid_queue() {
        let nested = format!("{}0{}", "[".repeat(130), "]".repeat(130));
        let json = format!(r#"{{"context":"Mix","orig_indices":{nested},"tracks":[{{"rating_key":"a"}}],"idx":0,"elapsed_ms":0,"orig_order":["a"]}}"#);
        let saved: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(saved.order(), [0]);
    }

    #[test]
    fn restore_distinguishes_duplicate_items_and_rejects_invalid_permutations() {
        let tracks = [3, 2, 1].map(|playlist_item| Track {
            rating_key: if playlist_item == 2 { "b" } else { "a" }.into(),
            playlist_item,
            ..Default::default()
        });
        let now = crate::Now::restored(String::new(), None, tracks.into(), 0, 0, None, vec![2, 1, 0], 1);
        let bytes = serde_json::to_vec(&Saved::snapshot(&now, false)).unwrap();
        let mut json = serde_json::to_value(Saved::snapshot(&now, false)).unwrap();
        for invalid in [serde_json::json!([-1, 1, 0]), serde_json::json!([2, "x", 0]), serde_json::json!("broken")] {
            json["orig_indices"] = invalid;
            let fallback: Saved = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(fallback.order(), [0, 1, 2]);
        }
        let mut saved: Saved = serde_json::from_slice(&bytes).unwrap();
        let ids = saved.order().iter().map(|&i| saved.tracks[i].playlist_item).collect::<Vec<_>>();
        assert_eq!(ids, [1, 2, 3]);
        for invalid in [vec![2, 1, 2], vec![9, 1, 0], vec![1, 0, 2], vec![1]] {
            saved.orig_indices = Some(Cow::Owned(invalid));
            assert_eq!(saved.order(), [0, 1, 2]);
        }
        saved.orig_order = vec!["b".into(), "missing".into()];
        assert_eq!(saved.order(), [1, 0, 2]);
    }
}
