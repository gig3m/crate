//! Plex service API and shared response types. Endpoint modules extend the same Client.
mod cache;
mod client;
mod home;
mod library;
mod library_sync;
mod playlists;
mod runtime;

pub use cache::{AUDIO_CACHE_MAX, audio_cache_dir, cache_dir, partial_path, prune_audio_cache};
pub use client::{Client, client_id, unreachable};
pub use home::{Home, HubItem, HubRow};
pub use library::{AlbumDetail, ArtistInfo, HistoryItem, SearchHit, TrackDetail};
pub use playlists::{Playlist, PlaylistDetail};
pub(crate) use library_sync::{AlbumResult, LibraryCache};
pub(crate) use runtime::{Channels, start};
pub use runtime::{ArtJob, ArtRequest, ArtResult, ArtistRequest, SearchRequest, TracksRequest};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Album {
    #[serde(default)]
    pub added_at: i64,
    pub rating_key: String,
    /// The artist's rating key (Plex parentRatingKey).
    #[serde(default)]
    pub artist_key: String,
    pub title: String,
    pub artist: String,
    pub year: String,
    pub thumb: String,
}

/// Loudness analysis for one track (Plex's audio stream fields). Gains are
/// dB relative to ReplayGain 2's -18 LUFS; peaks are linear sample peaks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Gain {
    pub track_db: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_db: Option<f32>,
    pub album_peak: Option<f32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Track {
    pub rating_key: String,
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
    pub part_key: String,
    pub album_key: String,
    pub album_title: String,
    /// Album cover path (same key as `Album::thumb`).
    pub thumb: String,
    /// Plex playlist item id when this came from a playlist (0 otherwise):
    /// tells duplicate tracks in one playlist apart.
    pub playlist_item: u64,
    /// The album's artist (`artist` is the track's own, which differs on
    /// compilations and soundtracks).
    pub album_artist: String,
    /// Track number on its disc, and the disc (0 when Plex has none).
    pub track_no: u32,
    pub disc: u32,
    /// The rating (0–10) Plex sent with the track, when it came from a
    /// listing that carries one (Crate::rating_of has the live value).
    pub rating: Option<f32>,
    /// A Plex listing carries current ratings, including unrated songs.
    /// A saved queue or mix must refresh those ratings on playback.
    #[serde(skip)]
    pub(crate) from_plex_listing: bool,
}

#[derive(Deserialize)]
struct HubEnvelope {
    #[serde(rename = "MediaContainer")]
    mc: HubContainer,
}

#[derive(Deserialize)]
struct HubContainer {
    #[serde(rename = "Hub", default)]
    hubs: Vec<Hub>,
}

#[derive(Deserialize)]
struct Hub {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    title: String,
    #[serde(rename = "hubIdentifier", default)]
    id: String,
    #[serde(rename = "Metadata", default)]
    metadata: Vec<HubMeta>,
}

#[derive(Deserialize)]
struct HubMeta {
    #[serde(rename = "ratingKey", default)]
    rating_key: String,
    #[serde(default)]
    title: String,
    #[serde(rename = "parentTitle", default)]
    parent_title: String,
    #[serde(rename = "grandparentTitle", default)]
    grandparent_title: String,
    #[serde(rename = "parentRatingKey", default)]
    parent_rating_key: String,
    #[serde(rename = "librarySectionID", default)]
    section: Option<serde_json::Value>,
    #[serde(default)]
    thumb: Option<String>,
    #[serde(default)]
    key: String,
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "MediaContainer")]
    mc: Container,
}

#[derive(Deserialize)]
struct Container {
    #[serde(rename = "Metadata", default)]
    metadata: Vec<Meta>,
    #[serde(rename = "playQueueID", default)]
    id: Option<u64>,
}

#[derive(Deserialize)]
struct Media {
    #[serde(rename = "Part", default)]
    part: Vec<Part>,
}

#[derive(Deserialize)]
struct Part {
    key: String,
}

fn number_or_string<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<i64>,D::Error>{
    let n=serde_json::Value::deserialize(d)?;
    Ok(n.as_i64().or_else(||n.as_str()?.parse().ok()))
}

// Plex playlist edits require a numeric occurrence ID. Missing or malformed
// IDs still allow playback but must never be used to edit a row.
fn playlist_item_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(serde_json::Value::deserialize(d)?.as_u64().unwrap_or_default())
}

#[derive(Deserialize)]
struct Meta {
    #[serde(rename = "playlistItemID", default, deserialize_with = "playlist_item_id")]
    playlist_item: u64,
    #[serde(rename = "addedAt", default, deserialize_with = "number_or_string")]
    added_at: Option<i64>,
    #[serde(rename = "ratingKey", default)]
    rating_key: String,
    title: String,
    #[serde(default)]
    duration: Option<u64>,
    #[serde(rename = "grandparentTitle", default)]
    grandparent_title: String,
    #[serde(rename = "Media", default)]
    media: Vec<Media>,
    #[serde(rename = "parentTitle", default)]
    parent_title: String,
    #[serde(rename = "parentRatingKey", default)]
    parent_rating_key: String,
    #[serde(rename = "viewCount", default)]
    view_count: Option<u64>,
    #[serde(default)]
    year: Option<u32>,
    #[serde(default)]
    thumb: Option<String>,
    #[serde(rename = "parentThumb", default)]
    parent_thumb: Option<String>,
    #[serde(rename = "lastViewedAt", default)]
    last_viewed_at: Option<i64>,
    /// A track's own artist when it differs from the album artist.
    #[serde(rename = "originalTitle", default)]
    original_title: Option<String>,
    #[serde(default)]
    index: Option<u32>,
    #[serde(rename = "parentIndex", default)]
    parent_index: Option<u32>,
    /// 0–10 (stars × 2); absent when unrated.
    #[serde(rename = "userRating", default, deserialize_with = "lenient_rating")]
    user_rating: Option<f32>,
}

/// userRating as a number, or a number in a string; anything else is no
/// rating rather than a failed response.
fn lenient_rating<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f32>, D::Error> {
    Ok(rating_value(&serde_json::Value::deserialize(d)?))
}

fn rating_value(value: &serde_json::Value) -> Option<f32> {
    match value {
        serde_json::Value::Number(n) => n.as_f64().map(|r| r as f32),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

impl Meta {
    fn into_album(self) -> Album {
        Album {
            added_at: self.added_at.unwrap_or_default(),
            artist_key: self.parent_rating_key,
            rating_key: self.rating_key,
            title: self.title,
            artist: self.parent_title,
            year: self.year.map(|y| y.to_string()).unwrap_or_default(),
            thumb: self.thumb.unwrap_or_default(),
        }
    }

    fn into_track(self) -> Option<Track> {
        let part_key = self.media.into_iter().next()?.part.into_iter().next()?.key;
        Some(Track {
            rating_key: self.rating_key,
            title: self.title,
            artist: self.original_title.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| self.grandparent_title.clone()),
            album_artist: self.grandparent_title,
            duration_ms: self.duration.unwrap_or(0),
            part_key,
            album_key: self.parent_rating_key,
            album_title: self.parent_title,
            thumb: self.parent_thumb.unwrap_or_default(),
            playlist_item: self.playlist_item,
            track_no: self.index.unwrap_or(0),
            disc: self.parent_index.unwrap_or(0),
            rating: self.user_rating,
            from_plex_listing: true,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn user_rating_number_string_or_junk() {
        let m = |j: &str| serde_json::from_str::<super::Meta>(j).unwrap().user_rating;
        assert_eq!(m(r#"{"title":"a","userRating":8.0}"#), Some(8.0));
        assert_eq!(m(r#"{"title":"a","userRating":"6"}"#), Some(6.0));
        assert_eq!(m(r#"{"title":"a","userRating":true}"#), None);
        assert_eq!(m(r#"{"title":"a"}"#), None);
    }
}
