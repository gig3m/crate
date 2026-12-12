//! Apply and persist the user's audio settings.
use crate::{Crate, mpris::Update as MprisUpdate, theme};
use gpui::{Context, Window};
use std::time::Duration;

impl Crate {
    /// The curve the engine should run (all zero when Off).
    pub(crate) fn eq_gains(&self) -> [f32; 10] {
        match self.eq_preset {
            theme::EqPreset::Off => [0.0; 10],
            theme::EqPreset::Custom => self.eq_custom,
            p => self.preset_curve(p).unwrap_or([0.0; 10]),
        }
    }

    /// A preset's fixed curve (AutoEQ: the loaded profile's).
    pub(crate) fn preset_curve(&self, p: theme::EqPreset) -> Option<[f32; 10]> {
        match p {
            theme::EqPreset::AutoEq => self.eq_autoeq.as_ref().map(|a| a.1),
            p => p.curve(),
        }
    }

    pub(crate) fn apply_eq(&mut self, save: bool, cx: &mut Context<Self>) {
        if let Some(e) = &self.playback.engine {
            e.set_eq(self.eq_gains());
        }
        if save && let Err(e) = theme::save_eq(self.eq_preset, &self.eq_custom) {
            self.status = format!("Couldn't save the EQ: {e}").into();
        }
        cx.notify();
    }

    /// A preset chip: load its curve into the sliders (Off keeps them as they are).
    pub(crate) fn set_eq_preset(&mut self, p: theme::EqPreset, window: &mut Window, cx: &mut Context<Self>) {
        // A pick still loading is overtaken by this choice.
        self.autoeq_pick_gen += 1;
        // AutoEQ without a profile yet: nothing to switch to.
        let p = if p == theme::EqPreset::AutoEq && self.eq_autoeq.is_none() { self.eq_preset } else { p };
        self.eq_preset = p;
        let shown = self.preset_curve(p).unwrap_or(self.eq_custom);
        for (s, g) in self.eq_sliders.iter().zip(shown) {
            s.update(cx, |s, cx| s.set_value(g, window, cx));
        }
        self.apply_eq(true, cx);
    }

    /// A slider moved: that makes the curve Custom (starting from what was shown).
    pub(crate) fn set_eq_band(&mut self, i: usize, db: f32, save: bool, cx: &mut Context<Self>) {
        self.autoeq_pick_gen += 1;
        if let Some(curve) = self.preset_curve(self.eq_preset) {
            self.eq_custom = curve;
        }
        self.eq_preset = theme::EqPreset::Custom;
        if let Some(g) = self.eq_custom.get_mut(i) {
            *g = if db.is_finite() { db.clamp(-12.0, 12.0) } else { 0.0 };
        }
        self.apply_eq(save, cx);
        if !save {
            // No release for keyboard/assistive steps: save once things settle.
            self.eq_save_gen += 1;
            let gen_id = self.eq_save_gen;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(800)).await;
                this.update(cx, |this, cx| {
                    if this.eq_save_gen == gen_id {
                        this.apply_eq(true, cx);
                    }
                })
                .ok();
            })
            .detach();
        }
    }

    pub(crate) fn set_fade(&mut self, secs: u32, cx: &mut Context<Self>) {
        if self.playback.fade_secs == secs {
            return;
        }
        self.playback.fade_secs = secs;
        if let Err(e) = theme::save_fade(secs) {
            self.status = format!("Couldn't save the fade setting: {e}").into();
        }
        // Retune the engine's unopened tracks (the next transition onward).
        self.sync_upcoming();
        cx.notify();
    }

    pub(crate) fn set_remote_quality(&mut self, kbps: u32, cx: &mut Context<Self>) {
        if self.playback.remote_kbps == kbps {
            return;
        }
        self.playback.remote_kbps = kbps;
        if let Err(e) = theme::save_remote_kbps(kbps) {
            self.status = format!("Couldn't save the streaming quality: {e}").into();
        }
        // The next track onward; the one playing keeps its stream.
        self.sync_upcoming();
        cx.notify();
    }

    pub(crate) fn set_leveling(&mut self, l: theme::Leveling, cx: &mut Context<Self>) {
        if self.leveling == l {
            return;
        }
        self.leveling = l;
        if let Err(e) = theme::save_leveling(l) {
            self.status = format!("Couldn't save the leveling setting: {e}").into();
        }
        let (tracks, idx) = self.playback.now.as_ref().map(|n| (n.tracks.clone(), n.idx)).unwrap_or_default();
        self.fill_gains(&tracks, idx, cx);
        cx.notify();
    }

    /// Set volume (perceptual 0..=1): applied live, saved, reported to MPRIS.
    pub(crate) fn set_volume(&mut self, v: f32, cx: &mut Context<Self>) {
        if !v.is_finite() {
            return;
        }
        let v = (v.clamp(0.0, 1.0) * 100.0).round() / 100.0;
        if v > 0.0 {
            self.playback.unmute_to = v;
        }
        self.playback.volume = v;
        if let Some(e) = &self.playback.engine {
            e.set_volume(v.powi(3));
        }
        let _ = self.mpris.send(MprisUpdate::Volume(v as f64));
        // Save once the slider settles, not on every scroll step.
        self.playback.volume_gen += 1;
        let gen_id = self.playback.volume_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(600)).await;
            this.update(cx, |this, _| {
                if this.playback.volume_gen == gen_id
                    && let Err(e) = theme::save_volume(this.playback.volume)
                {
                    this.status = format!("Volume not saved: {e}").into();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        let to = if self.playback.volume > 0.0 { 0.0 } else { self.playback.unmute_to.max(0.05) };
        let keep = self.playback.unmute_to;
        self.set_volume(to, cx);
        self.playback.unmute_to = keep;
    }
}
