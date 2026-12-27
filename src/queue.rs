//! Queue modes: shuffle and repeat, plus keeping the engine's upcoming
//! tracks in step with `Now::tracks` (gapless appends and reorders).

use std::collections::VecDeque;

use gpui::Context;

use crate::{Crate, Item, Source, plex::Track};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum Repeat {
    #[default]
    Off,
    All,
    One,
}

#[derive(Clone, Copy)]
enum Edit {
    Remove(usize),
    Move { from: usize, to: usize },
    Clear,
}

/// Only the track list and stop marker need to change before the decoder
/// accepts an edit. Keep the removed tracks for rollback, not a queue copy.
struct PendingEdit {
    edit: Edit,
    removed: Vec<Track>,
    stop_before: Option<usize>,
}

/// Follow a track (or its stop marker) across a drag.
fn moved_index(i: usize, from: usize, to: usize) -> usize {
    if i == from {
        to
    } else if from < i && to >= i {
        i - 1
    } else if from > i && to <= i {
        i + 1
    } else {
        i
    }
}

fn move_track(tracks: &mut [Track], from: usize, to: usize) {
    if from < to {
        tracks[from..=to].rotate_left(1);
    } else {
        tracks[to..=from].rotate_right(1);
    }
}

/// Fades apply only between albums. A queue edit changes the fade into
/// the moved song and the songs following its old and new positions.
fn fade_into(prev: Option<&Track>, track: &Track, fade_ms: u32) -> u32 {
    if fade_ms > 0 && prev.is_some_and(|p| p.album_key != track.album_key) { fade_ms } else { 0 }
}

fn refresh_fade(items: &mut VecDeque<Item>, first: usize, tracks: &[Track], i: usize, fade_ms: u32) {
    if let Some(item) = items.get_mut(i - first) {
        item.fade_ms = fade_into(tracks.get(i - 1), &tracks[i], fade_ms);
    }
}

impl Edit {
    /// Apply an already staged edit to the matching unopened audio items.
    fn apply_to_items(self, items: &mut VecDeque<Item>, first: usize, tracks: &[Track], fade_ms: u32) {
        match self {
            Self::Remove(i) => {
                items.remove(i - first);
                refresh_fade(items, first, tracks, i, fade_ms);
            }
            Self::Move { from, to } => {
                if from.abs_diff(to) == 1 {
                    items.swap(from - first, to - first);
                } else {
                    let moved = items.remove(from - first).unwrap();
                    items.insert(to - first, moved);
                }
                let successor = if from < to { from } else { from + 1 };
                for i in [successor, to, to + 1] {
                    refresh_fade(items, first, tracks, i, fade_ms);
                }
            }
            Self::Clear => unreachable!("clear replaces the queue"),
        }
    }

    fn stage(self, tracks: &mut Vec<Track>, first: usize, stop: &mut Option<usize>) -> Option<PendingEdit> {
        let stop_before = *stop;
        let editable = first..tracks.len();
        let removed = match self {
            Self::Remove(i) if editable.contains(&i) => {
                // A mark on this track falls back to the preceding track.
                if let Some(s) = stop && *s >= i {
                    *s = s.saturating_sub(1);
                }
                vec![tracks.remove(i)]
            }
            Self::Move { from, to } if editable.contains(&from) && editable.contains(&to) => {
                move_track(tracks, from, to);
                *stop = stop.map(|s| moved_index(s, from, to));
                Vec::new()
            }
            Self::Clear if !editable.is_empty() => {
                if stop.is_some_and(|s| s >= first) {
                    *stop = None;
                }
                tracks.split_off(first)
            }
            _ => return None,
        };
        Some(PendingEdit { edit: self, removed, stop_before })
    }
}

impl PendingEdit {
    fn rollback(self, tracks: &mut Vec<Track>, stop: &mut Option<usize>) {
        *stop = self.stop_before;
        match self.edit {
            Edit::Remove(i) => { tracks.splice(i..i, self.removed); }
            Edit::Move { from, to } => move_track(tracks, to, from),
            Edit::Clear => tracks.extend(self.removed),
        }
    }

    fn commit(self, now: &mut crate::Now, live: bool) -> usize {
        match self.edit {
            Edit::Remove(i) => {
                now.orig_order.retain_mut(|slot| {
                    if *slot == i {
                        return false;
                    }
                    if *slot > i {
                        *slot -= 1;
                    }
                    true
                });
                // A live handover has already set the exact new end.
                if !live && now.engine_end > i {
                    now.engine_end -= 1;
                }
            }
            Edit::Move { from, to } => {
                for slot in &mut now.orig_order {
                    *slot = moved_index(*slot, from, to);
                }
            }
            Edit::Clear => {
                now.orig_order.retain(|&i| i < now.tracks.len());
                now.engine_end = now.engine_end.min(now.tracks.len());
                // Only an accepted clear should turn off radio.
                now.refill = None;
            }
        }
        self.removed.len()
    }
}

impl crate::Now {
    /// Map original queue slots to their current indices, so even identical
    /// songs with different playlist item IDs can be put back exactly.
    fn inserted(&mut self, at: usize, count: usize, next: bool) {
        let mut pos = self.orig_order.len();
        if next {
            for (i, slot) in self.orig_order.iter_mut().enumerate() {
                if *slot == self.idx {
                    pos = i + 1;
                } else if *slot >= at {
                    *slot += count;
                }
            }
        }
        self.orig_order.splice(pos..pos, at..at + count);
    }

    /// Apply a permutation of the editable tail. Each swap puts one track
    /// in its final slot, without cloning tracks or their strings.
    fn move_to_slots(&mut self, from: usize, mut slots: Vec<usize>) {
        for i in &mut self.orig_order {
            if *i >= from {
                *i = from + slots[*i - from];
            }
        }
        let tracks = &mut self.tracks[from..];
        for i in 0..tracks.len() {
            while slots[i] != i {
                let to = slots[i];
                tracks.swap(i, to);
                slots.swap(i, to);
            }
        }
    }

    /// Return the inverse permutation for rollback if the decoder advances.
    pub(crate) fn reorder(&mut self, from: usize, shuffle: bool) -> Vec<usize> {
        let order = if shuffle {
            let mut order: Vec<_> = (0..self.tracks.len() - from).collect();
            crate::shuffle(&mut order);
            order
        } else {
            self.orig_order.iter().filter_map(|i| i.checked_sub(from)).collect()
        };
        let mut slots = vec![0; order.len()];
        for (to, &source) in order.iter().enumerate() {
            slots[source] = to;
        }
        self.move_to_slots(from, slots);
        order
    }
}

impl Crate {
    /// Linear leveling gain for `t` under the current setting: 10^(dB/20),
    /// held under 1/peak so it can't clip; 1.0 when off or not analyzed.
    pub(crate) fn level_gain(&self, t: &Track) -> f32 {
        use crate::theme::Leveling;
        let use_album = match self.leveling {
            Leveling::Off => return 1.0,
            Leveling::Track => false,
            Leveling::Album => true,
            Leveling::Smart => !self.playback.shuffle && self.playback.now.as_ref().is_some_and(|n| n.context_key.as_deref() == Some(t.album_key.as_str())),
        };
        self.gains.get(&t.rating_key).map_or(1.0, |g| linear_gain(g, use_album))
    }

    /// Engine items for `tracks`, with leveling gains and sweet fades.
    /// `prev` is the track played just before `tracks[0]` (None when the
    /// first item starts the engine).
    pub(crate) fn sources(&self, tracks: &[Track], prev: Option<&Track>) -> Vec<Item> {
        let fade_ms = self.playback.fade_secs.min(12) * 1000;
        tracks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let before = if i == 0 { prev } else { tracks.get(i - 1) };
                let mut item = Item { gain: self.level_gain(t), fade_ms: fade_into(before, t, fade_ms), ..self.source(t).into() };
                if let Some(path) = self.plex.sources.as_ref().and_then(|lib| lib.preferred(t)) {
                    item.fallback = Some(Box::new(item.src));
                    item.src = Source::File(path);
                }
                item
            })
            .collect()
    }

    /// A refresh may arrive before the decoder claims even the first
    /// track. It still starts at the seek offset, with no preceding fade.
    pub(crate) fn starting_sources(&self, tracks: &[Track], ms: u64) -> Vec<Item> {
        let mut queue = self.sources(tracks, None);
        if ms > 0 && let Some(first) = queue.first_mut() {
            let stream = first.fallback.as_deref_mut().unwrap_or(&mut first.src);
            if let Some(at) = stream.starting_at(ms) {
                *stream = at;
            }
        }
        queue
    }

    fn source(&self, t: &Track) -> Source {
        // Kept offline (on this server): play the local copy.
        if let Some(kept) = self.offline.local(&t.part_key) {
            return Source::File(kept);
        }
        if crate::providers::external(&t.rating_key) {
            return self.plex.library().and_then(|lib| lib.source(t, self.playback.remote_kbps))
                .unwrap_or_else(|_| Source::File(Default::default()));
        }
        let (base, token) = self.plex.endpoint().cloned().unwrap_or_else(|| ("offline://crate".into(), String::new()));
        let scope = crate::account::scope();
        let id = t.part_key.split('/').nth(3).unwrap_or("x").to_string();
        let kbps = self.transcode_kbps();
        if kbps > 0 {
            // Opus in Ogg: Plex's Plexamp profile picks Opus (Linux matches no
            // profile, 400), and the extra target swaps its MKV for Ogg, whose
            // pre-skip and final granule give sample-accurate track edges
            // (gapless; MKV's DiscardPadding isn't read by symphonia). Decoded
            // by audio::opus (libopus). The decision call must come first in
            // the same session or musicBitrate is ignored (wad
            // plex/music-transcode-400.md).
            const EXTRA: &str = "add-transcode-target%28type%3DmusicProfile%26context%3Dstreaming%26protocol%3Dhttp%26container%3Dogg%26audioCodec%3Dopus%26replace%3Dtrue%29";
            let q = format!(
                "path=%2Flibrary%2Fmetadata%2F{}&protocol=http&directPlay=0&directStream=0&mediaIndex=0&partIndex=0&offset=0&musicBitrate={kbps}&session={{session}}&X-Plex-Client-Profile-Name=Plexamp&X-Plex-Client-Profile-Extra={EXTRA}",
                t.rating_key
            );
            return Source::Http {
                jellyfin: None,
                url: format!("{base}/music/:/transcode/universal/start.ogg?{q}"),
                token,
                // Keeps `part-<id>.` so the engine label still names the part.
                cache: crate::plex::audio_cache_dir().join(format!("part-{id}.{scope}.tx{kbps}.ogg")),
                prepare: Some(format!("{base}/music/:/transcode/universal/decision?{q}")),
                len_ms: (t.duration_ms > 0).then_some(t.duration_ms),
                start_ms: 0,
            };
        }
        let ext = t.part_key.rsplit('.').next().unwrap_or("bin").to_string();
        Source::Http {
            jellyfin: None,
            url: format!("{base}{}", t.part_key),
            token,
            cache: crate::plex::audio_cache_dir().join(format!("part-{id}.{scope}.{ext}")),
            prepare: None,
            len_ms: None,
            start_ms: 0,
        }
    }

    /// How new tracks stream, for the connection badges.
    pub(crate) fn stream_mode(&self) -> String {
        match (crate::REMOTE.get().copied().unwrap_or(false), self.transcode_kbps()) {
            (false, _) => "direct play".into(),
            (true, 0) => "remote · direct play".into(),
            (true, k) => format!("remote · {k}k"),
        }
    }

    /// Bitrate to transcode new streams to: the remote quality setting when
    /// the server address in use isn't local, else 0 (original file).
    pub(crate) fn transcode_kbps(&self) -> u32 {
        if crate::REMOTE.get().copied().unwrap_or(false) { self.playback.remote_kbps } else { 0 }
    }

    /// Tracks the engine should get starting at queue index `from`: just that
    /// one under repeat-one (it ends, and we replay it), else the rest.
    pub(crate) fn engine_slice(&self, tracks: &[Track], from: usize) -> std::ops::Range<usize> {
        if self.playback.repeat == Repeat::One {
            from..(from + 1).min(tracks.len())
        } else {
            // "Stop after": the engine gets nothing past that track.
            from..self.playback.stop_after.map(|s| (s + 1).max(from + 1)).unwrap_or(tracks.len()).min(tracks.len())
        }
    }

    /// Hand the engine the tracks it hasn't opened yet, in `now.tracks` order.
    /// Retries if the decoder opens a track meanwhile.
    /// False if the engine kept advancing and still owns the previous sources.
    pub(crate) fn sync_upcoming(&mut self) -> bool {
        for _ in 0..5 {
            let Some(started) = self.playback.engine.as_ref().filter(|e| !e.is_closed()).map(|e| e.started()) else { return true };
            if self.hand_over(started) {
                return true;
            }
        }
        false
    }

    /// Replace the engine's unopened tracks with `now.tracks` from the point
    /// `started` implies. False if the decoder has moved on (or closed).
    fn hand_over(&mut self, started: usize) -> bool {
        let (Some(engine), Some(now)) = (self.playback.engine.as_ref(), self.playback.now.as_ref()) else { return true };
        let first = now.start_idx + started;
        if first > now.tracks.len() {
            return true;
        }
        // Repeat-one hands the engine just the current track; if the decoder
        // hasn't opened it yet (started == 0), it's still upcoming.
        let range = match self.playback.repeat {
            Repeat::One if started == 0 => first..(first + 1).min(now.tracks.len()),
            Repeat::One => first..first,
            // "Stop after": nothing past that track.
            _ => first..self.playback.stop_after.map(|s| (s + 1).max(first)).unwrap_or(now.tracks.len()).min(now.tracks.len()),
        };
        let tracks = &now.tracks[range.clone()];
        let srcs = if started == 0 {
            self.starting_sources(tracks, now.start_ms)
        } else {
            self.sources(tracks, now.tracks.get(first - 1))
        };
        if !engine.replace_upcoming(started, srcs) {
            return false;
        }
        let end = range.end;
        if let Some(n) = self.playback.now.as_mut() {
            n.engine_end = end;
        }
        true
    }

    /// Ordinary edits can reuse the decoder's prepared sources and gains.
    /// Stop marks and repeat-one can change which tracks the engine owns.
    /// During a download, a local copy may be ready before the album's
    /// final refresh. Resolve sources again until the job finishes.
    fn can_patch(&self, old_len: usize) -> bool {
        self.offline.job.is_none() && self.playback.stop_after.is_none() && self.playback.repeat != Repeat::One
            && self.playback.now.as_ref().is_some_and(|n| n.engine_end == old_len)
    }

    fn patch_upcoming(&mut self, started: usize, old_len: usize, edit: impl FnOnce(&mut VecDeque<Item>, usize, &[Track])) -> bool {
        let (Some(engine), Some(now)) = (&self.playback.engine, &mut self.playback.now) else { return false };
        let first = now.start_idx + started;
        if first > old_len || !engine.edit_upcoming(started, old_len - first, |items| edit(items, first, &now.tracks)) {
            return false;
        }
        now.engine_end = now.tracks.len();
        true
    }

    fn hand_over_insert(&mut self, started: usize, at: usize, old_len: usize) -> bool {
        if !self.can_patch(old_len) {
            return self.hand_over(started);
        }
        let tracks = &self.playback.now.as_ref().unwrap().tracks;
        let end = at + (tracks.len() - old_len);
        let added = self.sources(&tracks[at..end], tracks.get(at - 1));
        let fade_ms = self.playback.fade_secs.min(12) * 1000;
        self.patch_upcoming(started, old_len, |items, first, tracks| {
            let offset = at - first;
            if offset == items.len() {
                items.extend(added);
            } else {
                // Play next inserts at the front, or just after the
                // first track if the decoder hasn't opened it yet.
                items.reserve(added.len());
                for item in added.into_iter().rev() {
                    items.insert(offset, item);
                }
                refresh_fade(items, first, tracks, end, fade_ms);
            }
        })
    }

    /// The first queue index that can still be edited: after the current
    /// track and after anything the decoder has already opened.
    pub(crate) fn first_editable(&self) -> usize {
        let Some(now) = self.playback.now.as_ref() else { return usize::MAX };
        let decoded = self.playback.engine.as_ref().map(|e| e.started()).unwrap_or(0);
        (now.idx + 1).max(now.start_idx + decoded)
    }

    /// The decoder may open another track during handover. Undo and
    /// retry against its new position without copying the whole queue.
    fn edit_upcoming(&mut self, edit: Edit) -> Option<usize> {
        for _ in 0..5 {
            let started = self.playback.engine.as_ref().filter(|e| !e.is_closed()).map(|e| e.started());
            let first = self.first_editable();
            let now = self.playback.now.as_mut()?;
            let old_len = now.tracks.len();
            let pending = edit.stage(&mut now.tracks, first, &mut self.playback.stop_after)?;
            let fade_ms = self.playback.fade_secs.min(12) * 1000;
            // A clear drops a potentially huge queue. Use replacement so
            // the old sources are freed after releasing the decoder lock.
            let accepted = match started {
                None => true,
                Some(s) if matches!(edit, Edit::Clear) || !self.can_patch(old_len) => self.hand_over(s),
                Some(s) => self.patch_upcoming(s, old_len, |items, first, tracks| edit.apply_to_items(items, first, tracks, fade_ms)),
            };
            if accepted {
                let removed = pending.commit(self.playback.now.as_mut()?, started.is_some());
                self.queue_changed();
                return Some(removed);
            }
            pending.rollback(&mut self.playback.now.as_mut()?.tracks, &mut self.playback.stop_after);
        }
        None
    }

    /// Drop upcoming track `i` from the queue.
    pub(crate) fn remove_upcoming(&mut self, i: usize, cx: &mut Context<Self>) {
        if self.edit_upcoming(Edit::Remove(i)).is_none() {
            self.say("That track has already started loading; it can't be removed now");
        }
        cx.notify();
    }

    /// Move upcoming track `from` to position `to` (both still editable).
    pub(crate) fn move_upcoming(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from == to {
            return;
        }
        if self.edit_upcoming(Edit::Move { from, to }).is_none() {
            self.say("Those tracks have already started loading; they can't be moved now");
        }
        cx.notify();
    }

    /// Remove every upcoming track that can still be removed.
    pub(crate) fn clear_upcoming(&mut self, cx: &mut Context<Self>) {
        if let Some(removed) = self.edit_upcoming(Edit::Clear) {
            self.say(format!("Cleared {removed} upcoming track{}", if removed == 1 { "" } else { "s" }));
        } else {
            self.say("The next track has already started loading; nothing else to clear");
        }
        cx.notify();
    }

    /// Stop after the current track (`album`: after the rest of its album in
    /// the queue); again to cancel.
    pub(crate) fn toggle_stop_after(&mut self, album: bool, cx: &mut Context<Self>) {
        let Some(now) = self.playback.now.as_ref() else { return };
        let idx = now.idx;
        let end = if album {
            let key = now.tracks.get(idx).map(|t| t.album_key.clone()).unwrap_or_default();
            let mut e = idx;
            while now.tracks.get(e + 1).is_some_and(|t| t.album_key == key) {
                e += 1;
            }
            e
        } else {
            idx
        };
        let (was, label) = (self.playback.stop_after, if album { "this album" } else { "this track" });
        // The lit button always cancels, wherever its mark has moved since.
        self.playback.stop_after = if was.is_some() && self.playback.stop_after_album == album { None } else { Some(end) };
        self.playback.stop_after_album = album;
        self.sync_upcoming();
        self.say(if self.playback.stop_after.is_some() { format!("Stopping after {label}") } else { "Won't stop early".to_string() });
        cx.notify();
    }

    /// Play next (right after what the engine has already opened) or add to
    /// the end of the queue. Nothing playing: these start a queue.
    pub(crate) fn enqueue(&mut self, mut tracks: Vec<Track>, next: bool, label: String, cx: &mut Context<Self>) {
        if tracks.is_empty() {
            self.status = format!("{label}: nothing to queue").into();
            cx.notify();
            return;
        }
        let n = tracks.len();
        if std::env::var_os("CRATE_TRACE").is_some() {
            let st = self.playback.now.as_ref().map(|n| (n.idx, n.tracks.len(), n.finished, n.stopped, n.engine_end));
            eprintln!("[crate] enqueue {n} next={next} now={st:?} engine={} closed={}", self.playback.engine.is_some(), self.playback.engine.as_ref().is_some_and(|e| e.is_closed()));
        }
        if self.playback.now.is_none() {
            self.start_queue(label, None, tracks, 0, cx);
            return;
        }
        // Insert and hand over against the SAME `started`; if the decoder opens a
        // track in between, the engine refuses it and we redo it from the new point.
        let mut placed = None;
        for _ in 0..5 {
            // A closed engine (its queue ran out) takes no more tracks: treat it
            // as none; the poll loop or the resume below plays what's added.
            let started = self.playback.engine.as_ref().filter(|e| !e.is_closed()).map(|e| e.started());
            // What the decoder got through, even if it's closed: never insert before that.
            let decoded = self.playback.engine.as_ref().map(|e| e.started()).unwrap_or(0);
            let stop0 = self.playback.stop_after;
            let Some(now) = self.playback.now.as_mut() else { return };
            let opened = now.start_idx + decoded;
            let at = if next { (now.idx + 1).max(opened) } else { now.tracks.len() }.min(now.tracks.len());
            let old_len = now.tracks.len();
            now.tracks.splice(at..at, tracks);
            // The "stop after" mark stays on its track.
            self.playback.stop_after = stop0.map(|s| if at <= s { s + n } else { s });
            let Some(started) = started else {
                // A closed engine's end still points to the first unsent track.
                if now.engine_end > at {
                    now.engine_end += n;
                }
                placed = Some(at);
                break;
            };
            if self.hand_over_insert(started, at, old_len) {
                placed = Some(at);
                break;
            }
            // Undo and retry from where the decoder is now.
            self.playback.stop_after = stop0;
            tracks = self.playback.now.as_mut().unwrap().tracks.drain(at..at + n).collect();
        }
        let Some(at) = placed else {
            self.status = "Couldn't queue that (playback moved on); try again".into();
            cx.notify();
            return;
        };
        if let Some(now) = self.playback.now.as_mut() {
            now.inserted(at, n, next);
        }
        self.status = format!("{} {label}", if next { "Playing next:" } else { "Added to queue:" }).into();
        self.queue_changed();
        // The queue already ran out (not stopped): carry on with the new tracks.
        if let Some(now) = self.playback.now.as_ref()
            && now.finished
            && !now.stopped
            && !self.playback.stop_after.is_some_and(|s| now.engine_end > s)
        {
            let qid = now.queue_id;
            let all = &now.tracks;
            let missing: Vec<String> = self.missing_gains(&all[at.min(all.len())..(at + 50).min(all.len())], 0);
            if missing.is_empty() {
                self.play_from(at, 0, cx);
                self.fill_queue_gains(at, cx);
            } else {
                // Leveling: the first new track needs its gain before it starts (bounded).
                // Pause/Stop cancel the wait (they clear pending_start); Play/Next start at once.
                self.playback.pending_start = Some(qid);
                let rx = crate::plex_call(move |c| async move {
                    tokio::time::timeout(std::time::Duration::from_millis(1500), c.track_gains(missing)).await.map_err(|_| anyhow::anyhow!("timed out"))?
                });
                cx.spawn(async move |this, cx| {
                    let res = rx.await;
                    this.update(cx, |this, cx| {
                        if let Ok(result) = res {
                            this.apply_gains(result);
                        }
                        let current = this.playback.now.as_ref().is_some_and(|n| n.queue_id == qid);
                        // Start only if still waiting (nothing paused, stopped or started it).
                        let stopped = this.playback.stop_after.is_some_and(|s| this.playback.now.as_ref().is_some_and(|n| n.engine_end > s));
                        if current {
                            if !stopped && this.playback.pending_start == Some(qid) && this.playback.now.as_ref().is_some_and(|n| n.finished && !n.stopped) {
                                this.play_from(at, 0, cx);
                            }
                            this.fill_queue_gains(at, cx);
                        }
                    })
                    .ok();
                })
                .detach();
            }
        } else if self.leveling != crate::theme::Leveling::Off {
            // Prioritize the new tracks, then retry any failed batches.
            self.fill_queue_gains(at, cx);
        }
        cx.notify();
    }

    /// Guest DJ: once per track, add a sonically nearby library track (not
    /// already queued, from another album) right after it. Not on radio (it's
    /// sonic already) or repeat-one, and not after a DJ pick.
    pub(crate) fn guest_dj_tick(&mut self, cx: &mut Context<Self>) {
        let Some(now) = self.playback.now.as_ref() else { return };
        if !self.guest_dj || now.refill.is_some() || self.playback.repeat == Repeat::One || now.finished || now.stopped {
            return;
        }
        let qid = now.queue_id;
        let at = (qid, now.idx);
        // Playback moved on: picks that failed earlier may try again.
        if self.dj_seen != Some(at) {
            self.dj_seen = Some(at);
            for k in std::mem::take(&mut self.dj_retry) {
                self.dj_done.remove(&k);
            }
        }
        let key = (qid, now.tracks[now.idx].rating_key.clone());
        // Not after a DJ pick, not when the next track already is one, and once
        // per track per queue (recorded before the fetch, so an in-flight pick
        // can't be doubled; released again if the pick doesn't happen).
        let next_is_dj = now.tracks.get(now.idx + 1).is_some_and(|t| self.dj_keys.contains(&(qid, t.rating_key.clone())));
        if next_is_dj || self.dj_keys.contains(&key) || self.dj_done.contains(&key) {
            return;
        }
        self.dj_done.insert(key.clone());
        let cur = now.tracks[now.idx].clone();
        let queued: std::collections::HashSet<String> = now.tracks.iter().map(|t| t.rating_key.clone()).collect();
        let k = cur.rating_key.clone();
        let rx = crate::plex_call(move |c| async move { c.nearest_tracks(&k, 15).await });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            this.update(cx, |this, cx| {
                // Still the same track playing in the same, unfinished queue.
                let live = this.playback.now.as_ref().is_some_and(|n| (n.queue_id, n.idx) == at && !n.finished && !n.stopped);
                let near = match res {
                    Ok(Ok(near)) if live && this.guest_dj && this.playback.repeat != Repeat::One => near,
                    // No pick this time (moved on, toggled off, fetch failed): the
                    // track tries again when it next comes round, not on every poll
                    // while it's still playing.
                    _ => {
                        if live {
                            this.dj_retry.push(key.clone());
                        } else {
                            this.dj_done.remove(&key);
                        }
                        return;
                    }
                };
                let Some(pick) = near.into_iter().find(|t| !queued.contains(&t.rating_key) && t.album_key != cur.album_key) else { return };
                this.dj_keys.insert((qid, pick.rating_key.clone()));
                // Quietly: a toast for every pick would be noise.
                let (status, seen) = (this.status.clone(), this.status_seen.clone());
                this.enqueue(vec![pick], true, "Guest DJ".into(), cx);
                this.status = status;
                this.status_seen = seen;
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn toggle_shuffle(&mut self, cx: &mut Context<Self>) {
        self.playback.shuffle = !self.playback.shuffle;
        let stop = self.playback.stop_after;
        let mut accepted = self.playback.now.is_none();
        for _ in 0..5 {
            let started = self.playback.engine.as_ref().filter(|e| !e.is_closed()).map(|e| e.started());
            let first = self.first_editable();
            let Some(n) = self.playback.now.as_mut() else { break };
            let from = first.min(n.tracks.len());
            // A stop inside the reshuffled tail no longer points at the requested track.
            self.playback.stop_after = stop.filter(|&s| s < from);
            let undo = n.reorder(from, self.playback.shuffle);
            if started.is_none_or(|s| self.hand_over(s)) {
                accepted = true;
                break;
            }
            // The decoder opened a track meanwhile. Undo before retrying.
            if let Some(n) = self.playback.now.as_mut() {
                n.move_to_slots(from, undo);
            }
        }
        if !accepted {
            self.playback.stop_after = stop;
            self.playback.shuffle = !self.playback.shuffle;
            self.say("Couldn't change shuffle while playback moved on. Try again");
        }
        self.queue_changed();
        let _ = self.mpris.send(crate::mpris::Update::Modes { shuffle: self.playback.shuffle, repeat: self.playback.repeat });
        cx.notify();
    }

    pub(crate) fn cycle_repeat(&mut self, cx: &mut Context<Self>) {
        self.playback.repeat = match self.playback.repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
        self.apply_repeat(cx);
        let _ = self.mpris.send(crate::mpris::Update::Modes { shuffle: self.playback.shuffle, repeat: self.playback.repeat });
        cx.notify();
    }

    pub(crate) fn set_modes(&mut self, shuffle: Option<bool>, repeat: Option<Repeat>, cx: &mut Context<Self>) {
        if let Some(r) = repeat {
            self.playback.repeat = r;
            self.apply_repeat(cx);
        }
        if let Some(s) = shuffle
            && s != self.playback.shuffle
        {
            self.toggle_shuffle(cx);
            return;
        }
        let _ = self.mpris.send(crate::mpris::Update::Modes { shuffle: self.playback.shuffle, repeat: self.playback.repeat });
        cx.notify();
    }

    /// Push the repeat mode to the engine. Repeat-one must loop the track
    /// that's playing: if the decoder has already opened the next one (the
    /// last seconds of a track), restart at the current position instead.
    fn apply_repeat(&mut self, cx: &mut Context<Self>) {
        if self.playback.repeat == Repeat::One
            && let (Some(e), Some(n)) = (self.playback.engine.as_ref(), self.playback.now.as_ref())
            && n.start_idx + e.started() > n.idx + 1
        {
            let (i, ms) = (n.idx, n.elapsed_ms);
            self.playback.start_paused = n.paused;
            self.play_from(i, ms, cx);
            return;
        }
        self.sync_upcoming();
    }

    /// After the engine ran out: repeat-one replays, repeat-all wraps.
    /// Returns true if it started something.
    pub(crate) fn repeat_on_finish(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(n) = self.playback.now.as_ref() else { return false };
        if !n.finished || n.stopped {
            return false;
        }
        // Stopped on purpose ("stop after"): no repeat.
        if self.playback.stop_after.is_some_and(|s| n.engine_end > s) {
            return false;
        }
        match self.playback.repeat {
            Repeat::One => {
                let i = n.idx;
                self.play_from(i, 0, cx);
                true
            }
            Repeat::All if n.engine_end >= n.tracks.len() && n.refill.is_none() => {
                self.play_from(0, 0, cx);
                true
            }
            _ => false,
        }
    }
}

/// 10^(dB/20) for the album or track gain (falling back to the other when
/// one is missing), held under 1/peak so it can't clip. dB is bounded to
/// -24..+12; exactly 1.0 when there's nothing to apply.
pub(crate) fn linear_gain(g: &crate::plex::Gain, use_album: bool) -> f32 {
    let (db, peak) = if use_album { (g.album_db.or(g.track_db), g.album_peak.or(g.track_peak)) } else { (g.track_db.or(g.album_db), g.track_peak.or(g.album_peak)) };
    let Some(db) = db else { return 1.0 };
    let mut lin = 10f32.powf(db.clamp(-24.0, 12.0) / 20.0);
    match peak.filter(|p| *p > 0.0) {
        Some(p) => lin = lin.min(1.0 / p),
        // Without a peak a boost could clip: attenuate only.
        None => lin = lin.min(1.0),
    }
    if (lin - 1.0).abs() < 1e-4 { 1.0 } else { lin }
}

#[cfg(test)]
mod gain_tests {
    use super::linear_gain;
    use crate::plex::Gain;

    #[test]
    fn gains() {
        let g = Gain { track_db: Some(-5.46), track_peak: Some(0.97), album_db: Some(-8.27), album_peak: Some(0.99) };
        assert!((linear_gain(&g, false) - 10f32.powf(-5.46 / 20.0)).abs() < 1e-5);
        assert!((linear_gain(&g, true) - 10f32.powf(-8.27 / 20.0)).abs() < 1e-5);
        // A boost is held under the peak: +6 dB on a 0.8 peak gives 1/0.8.
        let quiet = Gain { track_db: Some(6.0), track_peak: Some(0.8), ..Default::default() };
        assert!((linear_gain(&quiet, false) - 1.25).abs() < 1e-5);
        // Album mode falls back to the track's gain when the album's is missing.
        assert!((linear_gain(&quiet, true) - 1.25).abs() < 1e-5);
        // Nothing analyzed: unity, exactly.
        assert_eq!(linear_gain(&Gain::default(), false), 1.0);
        assert_eq!(linear_gain(&Gain { track_db: Some(0.0), ..Default::default() }, false), 1.0);
        // No peak known: never boost.
        assert_eq!(linear_gain(&Gain { track_db: Some(6.0), ..Default::default() }, false), 1.0);
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;

    fn queue() -> crate::Now {
        let tracks = ["a", "c", "a", "b", "a"].map(|key| Track { rating_key: key.into(), ..Default::default() });
        let order = [0, 3, 2, 1, 4];
        let mut now = crate::Now::restored(String::new(), None, tracks.into(), 0, 0, Some("radio".into()), order.into(), 1);
        now.engine_end = now.tracks.len();
        now
    }

    fn keys(now: &crate::Now) -> Vec<&str> {
        now.tracks.iter().map(|t| t.rating_key.as_str()).collect()
    }

    #[test]
    fn rejected_clear_preserves_radio_and_retries_after_the_track_just_opened() {
        let mut now = queue();
        let mut stop = Some(2);
        let pending = Edit::Clear.stage(&mut now.tracks, 2, &mut stop).unwrap();
        assert_eq!(stop, None);
        pending.rollback(&mut now.tracks, &mut stop);
        assert_eq!(stop, Some(2));
        assert_eq!(keys(&now), ["a", "c", "a", "b", "a"]);
        assert_eq!(now.orig_order, [0, 3, 2, 1, 4]);
        assert_eq!(now.refill.as_deref(), Some("radio"));
        assert_eq!(now.engine_end, 5);

        let retry = Edit::Clear.stage(&mut now.tracks, 3, &mut stop).unwrap();
        assert_eq!(retry.commit(&mut now, false), 2);
        assert_eq!(stop, Some(2));
        assert_eq!(keys(&now), ["a", "c", "a"]);
        assert_eq!(now.orig_order, [0, 2, 1]);
        assert_eq!(now.refill, None);
        assert_eq!(now.engine_end, 3);
        assert!(Edit::Clear.stage(&mut now.tracks, 3, &mut stop).is_none());
    }

    #[test]
    fn move_and_remove_rollback_restore_positions_and_stop_marks() {
        for (edit, expected) in [(Edit::Move { from: 1, to: 3 }, 3), (Edit::Move { from: 3, to: 1 }, 2), (Edit::Remove(1), 0)] {
            let mut now = queue();
            let mut stop = Some(1);
            let pending = edit.stage(&mut now.tracks, 1, &mut stop).unwrap();
            assert_eq!(stop, Some(expected));
            pending.rollback(&mut now.tracks, &mut stop);
            assert_eq!(stop, Some(1));
            assert_eq!(keys(&now), ["a", "c", "a", "b", "a"]);
            assert!(edit.stage(&mut now.tracks, 2, &mut stop).is_none());
        }
    }

    #[test]
    fn unshuffle_keeps_duplicate_slots_and_is_reversible() {
        let mut now = queue();
        let undo = now.reorder(1, false);
        assert_eq!(keys(&now), ["a", "b", "a", "c", "a"]);
        now.move_to_slots(1, undo);
        assert_eq!(keys(&now), ["a", "c", "a", "b", "a"]);
        assert_eq!(now.orig_order, [0, 3, 2, 1, 4]);
    }

    #[test]
    fn edits_keep_gains_and_recompute_only_changed_album_boundaries() {
        // The first two tracks are already playing or opened. Repeated
        // albums and titles can still have different files and gains.
        let original: Vec<_> = ["a", "a", "a", "b", "b", "c", "a", "c", "c"].iter().enumerate()
            .map(|(i, &key)| Track { album_key: key.into(), part_key: i.to_string(), playlist_item: i as u64, ..Default::default() })
            .collect();
        for first in [1, 2, 4] {
            let build = |tracks: &[Track]| -> VecDeque<_> {
                (first..tracks.len()).map(|i| Item {
                    src: Source::File(tracks[i].part_key.clone().into()),
                    fallback: None,
                    gain: tracks[i].playlist_item as f32 / 10.0,
                    fade_ms: if tracks[i - 1].album_key == tracks[i].album_key { 0 } else { 3000 },
                }).collect()
            };
            for from in first..original.len() {
                for to in first..original.len() {
                    let edit = if from == to { Edit::Remove(from) } else { Edit::Move { from, to } };
                    let mut tracks = original.clone();
                    let mut items = build(&tracks);
                    edit.stage(&mut tracks, first, &mut None).unwrap();
                    edit.apply_to_items(&mut items, first, &tracks, 3000);
                    let expected = build(&tracks);
                    assert_eq!(items.len(), expected.len());
                    for (item, want) in items.iter().zip(expected) {
                        assert_eq!((item.src.label(), item.gain, item.fade_ms), (want.src.label(), want.gain, want.fade_ms));
                    }
                }
            }
        }
    }

    #[test]
    fn moving_and_removing_a_duplicate_keeps_the_other_playlist_item_in_place() {
        let tracks = ["x", "a", "b", "a"].iter().enumerate()
            .map(|(i, &key)| Track { rating_key: key.into(), playlist_item: i as u64 + 1, ..Default::default() }).collect();
        let mut now = crate::Now::restored(String::new(), None, tracks, 0, 0, None, vec![0, 1, 2, 3], 1);
        for edit in [Edit::Move { from: 3, to: 1 }, Edit::Remove(1)] {
            edit.stage(&mut now.tracks, 1, &mut None).unwrap().commit(&mut now, false);
        }
        now.reorder(1, true);
        now.reorder(1, false);
        assert_eq!(now.tracks.iter().map(|t| t.playlist_item).collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[test]
    fn play_next_uses_the_current_occurrence_and_leaves_opened_tracks_in_place() {
        let mut now = queue();
        now.idx = 2;
        now.tracks.insert(4, Track { rating_key: "new".into(), ..Default::default() });
        now.inserted(4, 1, true);
        assert_eq!(now.orig_order, [0, 3, 2, 4, 1, 5]);
        now.reorder(4, false);
        assert_eq!(keys(&now), ["a", "c", "a", "b", "new", "a"]);
    }

    #[test]
    fn removing_the_middle_copy_keeps_the_other_copies_in_their_slots() {
        let mut now = queue();
        let pending = Edit::Remove(2).stage(&mut now.tracks, 1, &mut None).unwrap();
        pending.commit(&mut now, false);
        assert_eq!(now.orig_order, [0, 2, 1, 3]);
    }

    #[test]
    fn removal_adjusts_only_an_offline_engine_end() {
        for live in [false, true] {
            let mut now = queue();
            let mut stop = Some(4);
            let pending = Edit::Remove(3).stage(&mut now.tracks, 2, &mut stop).unwrap();
            if live {
                now.engine_end = 4;
            }
            pending.commit(&mut now, live);
            assert_eq!(now.engine_end, 4);
            assert_eq!(now.orig_order, [0, 2, 1, 3]);
            assert_eq!(stop, Some(3));
        }
    }
}
