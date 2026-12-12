//! Queue modes: shuffle and repeat, plus keeping the engine's upcoming
//! tracks in step with `Now::tracks` (gapless appends and reorders).

use gpui::Context;

use crate::{Crate, Item, Source, plex::Track};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum Repeat {
    #[default]
    Off,
    All,
    One,
}

impl Crate {
    /// Linear leveling gain for `t` under the current setting: 10^(dB/20),
    /// held under 1/peak so it can't clip; 1.0 when off or not analyzed.
    pub(crate) fn level_gain(&self, t: &Track) -> f32 {
        use crate::theme::Leveling;
        let Some(g) = self.gains.get(&t.rating_key) else { return 1.0 };
        let album_in_order = !self.playback.shuffle && self.playback.now.as_ref().is_some_and(|n| n.context_key.as_deref() == Some(t.album_key.as_str()));
        let use_album = match self.leveling {
            Leveling::Off => return 1.0,
            Leveling::Track => false,
            Leveling::Album => true,
            Leveling::Smart => album_in_order,
        };
        linear_gain(g, use_album)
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
                // Sweet fades only between albums: gapless inside an album is never broken.
                let fade = match before {
                    Some(b) if fade_ms > 0 && b.album_key != t.album_key => fade_ms,
                    _ => 0,
                };
                Item { src: self.source(t), gain: self.level_gain(t), fade_ms: fade }
            })
            .collect()
    }

    fn source(&self, t: &Track) -> Source {
        if let Some(path) = self.plex.sources.as_ref().and_then(|lib| lib.preferred(t)) {
            return Source::File(path);
        }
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
    pub(crate) fn sync_upcoming(&mut self) {
        for _ in 0..5 {
            let Some(started) = self.playback.engine.as_ref().map(|e| e.started()) else { return };
            if self.hand_over(started) {
                return;
            }
        }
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
        let prev = range.start.checked_sub(1).and_then(|p| now.tracks.get(p));
        let srcs = self.sources(&now.tracks[range.clone()], prev);
        if !engine.replace_upcoming(started, srcs) {
            return false;
        }
        let end = range.end;
        if let Some(n) = self.playback.now.as_mut() {
            n.engine_end = end;
        }
        true
    }

    /// The first queue index that can still be edited: after the current
    /// track and after anything the decoder has already opened.
    pub(crate) fn first_editable(&self) -> usize {
        let Some(now) = self.playback.now.as_ref() else { return usize::MAX };
        let decoded = self.playback.engine.as_ref().map(|e| e.started()).unwrap_or(0);
        (now.idx + 1).max(now.start_idx + decoded)
    }

    /// Edit the upcoming tracks with `f` (which returns false to refuse) and
    /// hand the result to the engine, against the same decoder position; if
    /// the decoder moves on meanwhile, undo and try again.
    /// `f` also moves the "stop after" mark with its track, so the engine
    /// is handed the new order and the new stop point together.
    fn edit_upcoming(&mut self, mut f: impl FnMut(&mut crate::Now, usize, &mut Option<usize>) -> bool) -> bool {
        for _ in 0..5 {
            let started = self.playback.engine.as_ref().filter(|e| !e.is_closed()).map(|e| e.started());
            let first = self.first_editable();
            let stop_before = self.playback.stop_after;
            let mut stop = self.playback.stop_after;
            let Some(now) = self.playback.now.as_mut() else { return false };
            let before = (now.tracks.clone(), now.orig_order.clone(), now.engine_end);
            if !f(now, first, &mut stop) {
                return false;
            }
            self.playback.stop_after = stop;
            match started {
                None => return true,
                Some(s) if self.hand_over(s) => return true,
                Some(_) => {
                    self.playback.stop_after = stop_before;
                    if let Some(now) = self.playback.now.as_mut() {
                        (now.tracks, now.orig_order, now.engine_end) = before;
                    }
                }
            }
        }
        false
    }

    /// Drop upcoming track `i` from the queue.
    pub(crate) fn remove_upcoming(&mut self, i: usize, cx: &mut Context<Self>) {
        let ok = self.edit_upcoming(|now, first, stop| {
            if i < first || i >= now.tracks.len() {
                return false;
            }
            // The mark stays on its track (or the one before, if it's this one).
            if let Some(s) = stop.as_mut()
                && *s >= i
            {
                *s = s.saturating_sub(1);
            }
            let t = now.tracks.remove(i);
            if let Some(p) = now.orig_order.iter().rposition(|k| *k == t.rating_key) {
                now.orig_order.remove(p);
            }
            if now.engine_end > i {
                now.engine_end -= 1;
            }
            true
        });
        if !ok {
            self.say("That track has already started loading; it can't be removed now");
        }
        cx.notify();
    }

    /// Move upcoming track `from` to position `to` (both still editable).
    pub(crate) fn move_upcoming(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from == to {
            return;
        }
        let ok = self.edit_upcoming(|now, first, stop| {
            if from < first || to < first || from >= now.tracks.len() || to >= now.tracks.len() {
                return false;
            }
            let t = now.tracks.remove(from);
            now.tracks.insert(to, t);
            // The mark follows its track.
            if let Some(s) = stop.as_mut() {
                if *s == from {
                    *s = to;
                } else if from < *s && to >= *s {
                    *s -= 1;
                } else if from > *s && to <= *s {
                    *s += 1;
                }
            }
            true
        });
        if !ok {
            self.say("Those tracks have already started loading; they can't be moved now");
        }
        cx.notify();
    }

    /// Remove every upcoming track that can still be removed.
    pub(crate) fn clear_upcoming(&mut self, cx: &mut Context<Self>) {
        let mut removed = 0;
        let ok = self.edit_upcoming(|now, first, stop| {
            if first >= now.tracks.len() {
                return false;
            }
            // A stop on a track being cleared goes with it; one before stays.
            if stop.is_some_and(|s| s >= first) {
                *stop = None;
            }
            let gone: Vec<Track> = now.tracks.drain(first..).collect();
            removed = gone.len();
            for t in &gone {
                if let Some(p) = now.orig_order.iter().rposition(|k| *k == t.rating_key) {
                    now.orig_order.remove(p);
                }
            }
            now.engine_end = now.engine_end.min(now.tracks.len());
            // Radio: cleared means cleared, not refilled behind your back.
            now.refill = None;
            true
        });
        if ok {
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
    pub(crate) fn enqueue(&mut self, tracks: Vec<Track>, next: bool, label: String, cx: &mut Context<Self>) {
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
        for t in &tracks {
            self.request_thumb(&t.thumb.clone());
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
            now.tracks.splice(at..at, tracks.iter().cloned());
            // Shuffle-off order: right after the current track, or at the end.
            let cur_key = now.tracks.get(now.idx).map(|t| t.rating_key.clone());
            let opos = if next { cur_key.and_then(|k| now.orig_order.iter().position(|o| *o == k)).map(|p| p + 1).unwrap_or(now.orig_order.len()) } else { now.orig_order.len() };
            now.orig_order.splice(opos..opos, tracks.iter().map(|t| t.rating_key.clone()));
            // Tracks before `at` that were handed to the engine shift with the insert.
            if now.engine_end > at {
                now.engine_end += n;
            }
            // The "stop after" mark stays on its track.
            self.playback.stop_after = stop0.map(|s| if at <= s { s + n } else { s });
            match started {
                // No live engine (finished or stopped): nothing to hand over.
                None => {
                    placed = Some(at);
                    break;
                }
                Some(s) if self.hand_over(s) => {
                    placed = Some(at);
                    break;
                }
                Some(_) => {
                    // Undo and retry from where the decoder is now.
                    self.playback.stop_after = stop0;
                    if let Some(now) = self.playback.now.as_mut() {
                        now.tracks.drain(at..at + n);
                        now.orig_order.drain(opos..opos + n);
                        if now.engine_end > at + n {
                            now.engine_end -= n;
                        }
                    }
                }
            }
        }
        let Some(at) = placed else {
            self.status = "Couldn't queue that (playback moved on); try again".into();
            cx.notify();
            return;
        };
        self.status = format!("{} {label}", if next { "Playing next:" } else { "Added to queue:" }).into();
        // The queue already ran out (not stopped): carry on with the new tracks.
        if let Some(now) = self.playback.now.as_ref()
            && now.finished
            && !now.stopped
            && !self.playback.stop_after.is_some_and(|s| now.engine_end > s)
        {
            let (all, qid) = (now.tracks.clone(), now.queue_id);
            let missing: Vec<String> = self.missing_gains(&all[at.min(all.len())..(at + 50).min(all.len())], 0);
            if missing.is_empty() {
                self.play_from(at, 0, cx);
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
                        match res {
                            Ok(Ok(found)) => this.gains.extend(found),
                            Ok(Err(e)) => eprintln!("[crate] loudness: {e:#}"),
                            Err(_) => {}
                        }
                        let current = this.playback.now.as_ref().is_some_and(|n| n.queue_id == qid);
                        // Start only if still waiting (nothing paused, stopped or started it).
                        let stopped = this.playback.stop_after.is_some_and(|s| this.playback.now.as_ref().is_some_and(|n| n.engine_end > s));
                        if current && !stopped && this.playback.pending_start == Some(qid) && this.playback.now.as_ref().is_some_and(|n| n.finished && !n.stopped) {
                            this.play_from(at, 0, cx);
                        }
                        // Either way, while it's the current queue: retune and load the rest.
                        if current {
                            let all = this.playback.now.as_ref().map(|n| n.tracks.clone()).unwrap_or_default();
                            this.sync_upcoming();
                            this.fill_gains(&all, at, cx);
                        }
                    })
                    .ok();
                })
                .detach();
            }
        } else if self.leveling != crate::theme::Leveling::Off {
            // Loudness for the new tracks, then retune the engine's upcoming ones.
            let all = self.playback.now.as_ref().map(|n| n.tracks.clone()).unwrap_or_default();
            self.fill_gains(&all, at, cx);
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
        // The upcoming order is about to change: a stop past the current
        // track no longer points at what was asked for.
        let reshuffled_from = self.first_editable();
        if self.playback.stop_after.is_some_and(|s| s >= reshuffled_from) {
            self.playback.stop_after = None;
        }
        // Reorder and hand over against the SAME `started`: if the decoder opens a
        // track in between, replace_upcoming fails and we redo it from the new point.
        for _ in 0..5 {
            let started = self.playback.engine.as_ref().map(|e| e.started());
            let Some(n) = self.playback.now.as_mut() else { break };
            let from = (n.start_idx + started.unwrap_or(0)).max(n.idx + 1).min(n.tracks.len());
            let before = n.tracks[from..].to_vec();
            if self.playback.shuffle {
                crate::shuffle(&mut n.tracks[from..]);
            } else {
                let pos: std::collections::HashMap<&str, usize> =
                    n.orig_order.iter().enumerate().map(|(i, k)| (k.as_str(), i)).collect();
                n.tracks[from..].sort_by_key(|t| pos.get(t.rating_key.as_str()).copied().unwrap_or(usize::MAX));
            }
            let Some(started) = started else { break };
            if self.hand_over(started) {
                break;
            }
            // The decoder opened a track meanwhile: the engine refused this order,
            // so undo it and rebuild from the new position.
            if let Some(n) = self.playback.now.as_mut() {
                n.tracks.truncate(from);
                n.tracks.extend(before);
            }
        }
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
