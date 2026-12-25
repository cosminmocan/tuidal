//! tidal.rs — Cliente de Tidal: búsqueda, biblioteca y reproducción sobre session.rs.

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

use crate::session::{Session, TidalError};

// ─── Calidades ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Quality {
    #[serde(rename = "HI_RES_LOSSLESS")]
    HiResLossless,
    Lossless,
    High,
}

impl Quality {
    pub fn as_api_str(&self) -> &'static str {
        match self {
            Quality::HiResLossless => "HI_RES_LOSSLESS",
            Quality::Lossless      => "LOSSLESS",
            Quality::High          => "HIGH",
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Quality::HiResLossless => "HiRes FLAC 24bit",
            Quality::Lossless      => "FLAC 16bit/44.1kHz",
            Quality::High          => "AAC 320kbps",
        }
    }
    pub fn from_api_str(s: &str) -> Option<Self> {
        match s {
            "HI_RES_LOSSLESS" => Some(Quality::HiResLossless),
            "LOSSLESS"        => Some(Quality::Lossless),
            "HIGH"            => Some(Quality::High),
            _                 => None,
        }
    }
}

// ─── Modelos ──────────────────────────────────────────────────────────────────

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Artist {
    pub id:   u64,
    pub name: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Album {
    pub id:    u64,
    pub title: String,
    pub cover_url: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Track {
    pub id:            u64,
    pub title:         String,
    pub duration:      u64,
    pub track_number:  Option<u32>,
    pub artists:       Vec<Artist>,
    pub album:         Album,
    pub audio_quality: Option<String>,
    pub explicit:      Option<bool>,
}

impl Track {
    pub fn artist_names(&self) -> String {
        self.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")
    }

    pub fn duration_str(&self) -> String {
        let m = self.duration / 60;
        let s = self.duration % 60;
        format!("{m}:{s:02}")
    }

    pub fn quality_icon(&self) -> &'static str {
        match self.audio_quality.as_deref() {
            Some("HI_RES_LOSSLESS") => "◈",
            Some("LOSSLESS")        => "◆",
            _                       => "◇",
        }
    }
}

// Modelo para álbumes de la colección
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FavAlbum {
    pub id:               u64,
    pub title:            String,
    pub number_of_tracks: u32,
    pub duration:         u64,
    pub artists:          Vec<Artist>,
    pub cover_url:        Option<String>,
}

impl FavAlbum {
    pub fn artist_names(&self) -> String {
        self.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")
    }
}

#[derive(Debug, Clone)]
pub struct StreamInfo {
    pub url:         String,
    pub bit_depth:   Option<u32>,
    pub sample_rate: u32,
    pub codec:       String,
    pub quality:     Option<String>,
}

#[derive(Debug, Clone)]
pub struct CoverInfo {
    pub url: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub uuid:             String,
    pub title:            String,
    pub number_of_tracks: u32,
    pub duration:         u64,
    #[serde(rename = "type")]
    pub playlist_type:    String,   // "USER", "EDITORIAL", "ARTIST"
    pub public_playlist:  Option<bool>,
    pub image:            Option<String>,
    pub square_image:     Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mix {
    pub id:    String,
    pub title: String,
    pub sub_title: Option<String>,
}

// ─── Respuestas de Tidal ──────────────────────────────────────────────────────

/// Entries asked for per request: the most Tidal allows. Its order isn't stable between
/// requests, so small pages repeat some entries and lose others.
const PAGE_SIZE: u64 = 10_000;
/// Stops paging if Tidal ever reports a nonsensical total.
const MAX_PAGES: usize = 20;

/// The artist list can be missing, e.g. on removed tracks; `artist` alone is the fallback.
fn parse_artists(json: &Value) -> Vec<Artist> {
    let parse = |a: &Value| Some(Artist { id: a["id"].as_u64()?, name: a["name"].as_str()?.to_string() });
    let artists: Vec<Artist> = json["artists"].as_array().into_iter().flatten().filter_map(parse).collect();
    if artists.is_empty() { parse(&json["artist"]).into_iter().collect() } else { artists }
}

fn thumbnail(album: &Value) -> Option<String> {
    album["cover"].as_str().map(|id| cover_url(id, 320))
}

fn parse_track(json: &Value) -> Option<Track> {
    let album = &json["album"];
    Some(Track {
        id:            json["id"].as_u64()?,
        title:         json["title"].as_str()?.to_string(),
        duration:      json["duration"].as_u64().unwrap_or(0),
        track_number:  json["trackNumber"].as_u64().and_then(|n| u32::try_from(n).ok()),
        artists:       parse_artists(json),
        album:         Album {
            id:        album["id"].as_u64().unwrap_or(0),
            title:     album["title"].as_str().unwrap_or_default().to_string(),
            cover_url: thumbnail(album),
        },
        audio_quality: json["audioQuality"].as_str().map(str::to_string),
        explicit:      json["explicit"].as_bool(),
    })
}

fn parse_album(json: &Value) -> Option<FavAlbum> {
    Some(FavAlbum {
        id:               json["id"].as_u64()?,
        title:            json["title"].as_str()?.to_string(),
        number_of_tracks: json["numberOfTracks"].as_u64().unwrap_or(0) as u32,
        duration:         json["duration"].as_u64().unwrap_or(0),
        artists:          parse_artists(json),
        cover_url:        thumbnail(json),
    })
}

fn parse_playlist(json: &Value) -> Option<Playlist> {
    let text = |key: &str| json[key].as_str().map(str::to_string);
    Some(Playlist {
        uuid:             text("uuid")?,
        title:            text("title")?,
        number_of_tracks: json["numberOfTracks"].as_u64().unwrap_or(0) as u32,
        duration:         json["duration"].as_u64().unwrap_or(0),
        playlist_type:    text("type").unwrap_or_else(|| "USER".into()),
        public_playlist:  json["publicPlaylist"].as_bool(),
        image:            text("image"),
        square_image:     text("squareImage"),
    })
}

/// Entries come bare, or wrapped as `{"type": "track", "item": {...}}`. Videos can't be played here.
fn parse_items<T>(list: &Value, parse: fn(&Value) -> Option<T>) -> Vec<T> {
    list["items"].as_array().into_iter().flatten()
        .filter_map(|entry| match entry.get("item") {
            Some(_) if entry["type"] == "video" => None,
            Some(item) => parse(item),
            None => parse(entry),
        })
        .collect()
}

/// Tidal describes a page as rows of modules, each holding one list.
fn page_modules(page: &Value) -> impl Iterator<Item = &Value> {
    page["rows"].as_array().into_iter().flatten()
        .flat_map(|row| row["modules"].as_array().into_iter().flatten())
}

/// The mixes that hold music, each with its `mixType`.
fn parse_mixes(page: &Value) -> Vec<(Mix, &str)> {
    page_modules(page)
        .filter(|module| module["type"] == "MIX_LIST")
        .flat_map(|module| module["pagedList"]["items"].as_array().into_iter().flatten())
        .filter_map(|mix| {
            let kind = mix["mixType"].as_str().unwrap_or_default();
            if kind.starts_with("VIDEO") { return None; }
            Some((Mix {
                id:        mix["id"].as_str()?.to_string(),
                title:     mix["title"].as_str()?.to_string(),
                sub_title: mix["subTitle"].as_str().map(str::to_string),
            }, kind))
        })
        .collect()
}

// ─── Reproducción ─────────────────────────────────────────────────────────────

const COVER_BASE: &str = "https://resources.tidal.com/images/";

fn cover_url(cover_id: &str, size: u32) -> String {
    format!("{COVER_BASE}{}/{size}x{size}.jpg", cover_id.replace('-', "/"))
}

/// The player-sized version of a track list thumbnail. Only Tidal's own image URLs are
/// accepted, since tracks queued through the HTTP API can carry any URL.
pub fn large_cover(thumbnail: &str) -> Option<String> {
    let path = thumbnail.strip_prefix(COVER_BASE)?;
    let (id, _size) = path.rsplit_once('/')?;
    Some(format!("{COVER_BASE}{id}/640x640.jpg"))
}

fn is_lossless(quality: &str) -> bool {
    matches!(quality, "HI_RES_LOSSLESS" | "LOSSLESS")
}

/// Reads a `playbackinfopostpaywall` answer. Tidal describes a stream either as a plain
/// file URL (BTS) or as a list of segments (a DASH manifest, handed to mpv as it is).
fn parse_playback(info: &Value, requested: &str) -> Result<StreamInfo> {
    let served = info["audioQuality"].as_str().unwrap_or(requested);
    let encoded = info["manifest"].as_str().unwrap_or_default();
    let raw = BASE64.decode(encoded)?;
    let mime = info["manifestMimeType"].as_str().unwrap_or_default();

    let (url, codecs) = if mime.contains("vnd.tidal.bts") {
        let manifest: Value = serde_json::from_slice(&raw)?;
        if manifest["encryptionType"].as_str().is_some_and(|e| e != "NONE") {
            return Err(anyhow!("the stream is encrypted"));
        }
        let url = manifest["urls"][0].as_str().ok_or_else(|| anyhow!("Sin URL de stream"))?;
        (url.to_string(), manifest["codecs"].as_str().unwrap_or_default().to_lowercase())
    } else if mime.contains("dash+xml") {
        let xml = String::from_utf8_lossy(&raw);
        let codecs = xml.split_once("codecs=\"").and_then(|(_, rest)| rest.split_once('"'));
        (format!("data://application/dash+xml;base64,{encoded}"),
         codecs.map(|(codecs, _)| codecs.to_lowercase()).unwrap_or_default())
    } else {
        return Err(anyhow!("unknown stream format: {mime}"));
    };

    let codec = if codecs.contains("mp4a") || codecs.contains("aac") {
        "aac"
    } else if codecs.contains("flac") || is_lossless(served) {
        "flac"
    } else {
        "aac"
    };
    let number = |key: &str| info[key].as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0);
    Ok(StreamInfo {
        url,
        bit_depth:   if codec == "aac" { None } else { number("bitDepth").or(Some(16)) },
        sample_rate: number("sampleRate").unwrap_or(44100),
        codec:       codec.to_string(),
        quality:     Some(served.to_string()),
    })
}

// ─── Cliente ──────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct TidalClient {
    pub quality:     Quality,
    /// Shared by every clone, so there is one refresh lock and one backoff for the whole app.
    pub session:     Arc<Session>,
}

impl TidalClient {
    pub fn new() -> Self {
        Self { quality: Quality::Lossless, session: Arc::new(Session::new()) }
    }

    pub fn with_quality(&self, quality: Quality) -> Self {
        Self { quality, session: self.session.clone() }
    }

    /// Fetches a whole list, however many pages it takes.
    async fn get_all<T>(&self, path: &str, query: &[(&str, &str)], parse: fn(&Value) -> Option<T>) -> Result<Vec<T>> {
        let mut found = Vec::new();
        let mut offset = 0;
        for _ in 0..MAX_PAGES {
            let (limit, start) = (PAGE_SIZE.to_string(), offset.to_string());
            let mut full = vec![("limit", limit.as_str()), ("offset", start.as_str())];
            full.extend_from_slice(query);
            let page = self.session.get(path, &full).await?;
            found.extend(parse_items(&page, parse));
            // Tidal leaves unavailable entries out of a page, so its length says nothing
            // about where the next one starts.
            offset += page["limit"].as_u64().filter(|n| *n > 0).unwrap_or(PAGE_SIZE);
            if offset >= page["totalNumberOfItems"].as_u64().unwrap_or(0) { break; }
        }
        Ok(found)
    }

    // ── Búsqueda y biblioteca ─────────────────────────────────────────────────

    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<Track>> {
        let found = self.session.get("search", &[
            ("query", query), ("types", "TRACKS"), ("limit", &limit.to_string()), ("offset", "0"),
        ]).await?;
        Ok(parse_items(&found["tracks"], parse_track))
    }

    /// Newest first.
    async fn favorites<T>(&self, kind: &str, parse: fn(&Value) -> Option<T>) -> Result<Vec<T>> {
        let user = self.session.user_id().await?;
        let newest_first = [("order", "DATE"), ("orderDirection", "DESC")];
        self.get_all(&format!("users/{user}/favorites/{kind}"), &newest_first, parse).await
    }

    pub async fn get_favorite_tracks(&self) -> Result<Vec<Track>> {
        self.favorites("tracks", parse_track).await
    }

    pub async fn get_favorite_albums(&self) -> Result<Vec<FavAlbum>> {
        self.favorites("albums", parse_album).await
    }

    pub async fn get_album_tracks(&self, album_id: u64) -> Result<Vec<Track>> {
        self.get_all(&format!("albums/{album_id}/tracks"), &[], parse_track).await
    }

    pub async fn get_user_playlists(&self) -> Result<Vec<Playlist>> {
        let user = self.session.user_id().await?;
        self.get_all(&format!("users/{user}/playlists"), &[], parse_playlist).await
    }

    pub async fn get_playlist_tracks(&self, uuid: &str) -> Result<Vec<Track>> {
        // The id can come from the HTTP API and ends up in the path.
        if uuid.is_empty() || !uuid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(anyhow!("invalid playlist id"));
        }
        self.get_all(&format!("playlists/{uuid}/tracks"), &[], parse_track).await
    }

    async fn mixes_page(&self) -> Result<Value> {
        Ok(self.session.get("pages/my_collection_my_mixes", &[("deviceType", "BROWSER")]).await?)
    }

    pub async fn get_user_mixes(&self) -> Result<Vec<Mix>> {
        Ok(parse_mixes(&self.mixes_page().await?).into_iter().map(|(mix, _)| mix).collect())
    }

    pub async fn get_mix_tracks(&self, mix_id: &str) -> Result<Vec<Track>> {
        let page = self.session.get("pages/mix", &[("mixId", mix_id), ("deviceType", "BROWSER")]).await?;
        Ok(page_modules(&page)
            .filter(|module| module["type"] != "VIDEO_LIST")
            .find(|module| module["pagedList"].is_object())
            .map(|module| parse_items(&module["pagedList"], parse_track))
            .unwrap_or_default())
    }

    /// The "New Releases" mix. Not every account has one, so the first mix stands in for it.
    pub async fn get_new_releases(&self) -> Result<Vec<Track>> {
        let page = self.mixes_page().await?;
        let mixes = parse_mixes(&page);
        let mix = mixes.iter().find(|(_, kind)| *kind == "NEW_RELEASE_MIX").or(mixes.first());
        match mix {
            Some((mix, _)) => self.get_mix_tracks(&mix.id).await,
            None => Ok(Vec::new()),
        }
    }

    pub async fn get_track_radio(&self, track_id: u64) -> Result<Vec<Track>> {
        let radio = self.session.get(&format!("tracks/{track_id}/radio"), &[("limit", "100")]).await?;
        Ok(parse_items(&radio, parse_track))
    }

    // ── Reproducción ──────────────────────────────────────────────────────────

    /// Finds a playable URL, stepping down in quality when Tidal can't serve the chosen one.
    pub async fn get_stream_info(&self, track_id: u64) -> Result<StreamInfo> {
        let chain: &[&str] = match self.quality {
            Quality::HiResLossless => &["HI_RES_LOSSLESS", "LOSSLESS", "HIGH"],
            Quality::Lossless      => &["LOSSLESS", "HIGH"],
            Quality::High          => &["HIGH"],
        };
        let mut last_error = anyhow!("Sin URL de stream");
        for quality in chain {
            match self.stream_at(track_id, quality).await {
                Ok(info) => return Ok(info),
                Err(e) => match e.downcast_ref::<TidalError>() {
                    // About this track or quality: a lower one may still work.
                    None | Some(TidalError::Api { .. } | TidalError::Other(_)) => last_error = e,
                    // About the session or the connection: asking again won't help.
                    Some(_) => return Err(e),
                },
            }
        }
        Err(last_error)
    }

    async fn stream_at(&self, track_id: u64, quality: &str) -> Result<StreamInfo> {
        let info = self.session.get(&format!("tracks/{track_id}/playbackinfopostpaywall"), &[
            ("playbackmode", "STREAM"),
            ("audioquality", quality),
            ("assetpresentation", "FULL"),
        ]).await?;
        parse_playback(&info, quality)
    }

    pub async fn get_cover(&self, track_id: u64) -> Result<CoverInfo> {
        let track = self.session.get(&format!("tracks/{track_id}"), &[]).await?;
        let id = track["album"]["cover"].as_str().ok_or_else(|| anyhow!("the album has no cover"))?;
        Ok(CoverInfo { url: cover_url(id, 640) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::mock_session;
    use serde_json::json;

    fn playback(quality: &str, codecs: &str, extra: Value) -> Value {
        let manifest = json!({"mimeType": "audio/x", "codecs": codecs, "encryptionType": "NONE",
                              "urls": ["https://audio.example/a"]});
        let mut info = json!({"audioQuality": quality, "manifestMimeType": "application/vnd.tidal.bts",
                              "manifest": BASE64.encode(manifest.to_string())});
        info.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        info
    }

    fn client(session: Arc<Session>, quality: Quality) -> TidalClient {
        TidalClient { quality, session }
    }

    #[tokio::test]
    async fn playing_a_track_takes_one_request() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        session.check().await.unwrap();
        mock.on("tracks/7/playbackinfopostpaywall", 200,
                playback("LOSSLESS", "flac", json!({"bitDepth": 16, "sampleRate": 48000})));
        let info = client(session, Quality::Lossless).get_stream_info(7).await.unwrap();
        assert_eq!(info.url, "https://audio.example/a");
        assert_eq!((info.codec.as_str(), info.bit_depth, info.sample_rate), ("flac", Some(16), 48000));
        assert_eq!(mock.paths(), ["sessions", "tracks/7/playbackinfopostpaywall"]);
    }

    #[tokio::test]
    async fn reports_the_quality_tidal_actually_served() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        mock.on("tracks/7/playbackinfopostpaywall", 200, playback("HIGH", "mp4a.40.2", json!({})));
        let info = client(session, Quality::Lossless).get_stream_info(7).await.unwrap();
        assert_eq!((info.quality.as_deref(), info.codec.as_str(), info.bit_depth), (Some("HIGH"), "aac", None));
    }

    #[tokio::test]
    async fn steps_down_when_a_quality_is_unavailable() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        let path = "tracks/7/playbackinfopostpaywall";
        mock.on(path, 401, json!({"subStatus": 4005, "userMessage": "Asset is not ready for playback"}));
        mock.on(path, 200, playback("LOSSLESS", "flac", json!({})));
        let info = client(session, Quality::HiResLossless).get_stream_info(7).await.unwrap();
        assert_eq!(info.quality.as_deref(), Some("LOSSLESS"));
    }

    #[tokio::test]
    async fn rate_limit_does_not_try_lower_qualities() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        mock.on("tracks/7/playbackinfopostpaywall", 429, json!({}));
        assert!(client(session, Quality::HiResLossless).get_stream_info(7).await.is_err());
        assert_eq!(mock.paths(), ["sessions", "tracks/7/playbackinfopostpaywall"]);
    }

    fn dash(quality: &str) -> Value {
        let mpd = r#"<MPD><Representation id="0" codecs="flac" audioSamplingRate="44100"/></MPD>"#;
        json!({"audioQuality": quality, "manifestMimeType": "application/dash+xml", "bitDepth": 16,
               "sampleRate": 44100, "manifest": BASE64.encode(mpd)})
    }

    #[test]
    fn dash_manifests_are_handed_to_mpv_inline() {
        let info = parse_playback(&dash("LOSSLESS"), "LOSSLESS").unwrap();
        assert!(info.url.starts_with("data://application/dash+xml;base64,"));
        assert_eq!((info.codec.as_str(), info.bit_depth), ("flac", Some(16)));
    }

    #[tokio::test]
    async fn hires_streams_keep_their_bit_depth_and_sample_rate() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        let mut hires = dash("HI_RES_LOSSLESS");
        hires["bitDepth"] = 24.into();
        hires["sampleRate"] = 192000.into();
        mock.on("tracks/7/playbackinfopostpaywall", 200, hires);
        let info = client(session, Quality::HiResLossless).get_stream_info(7).await.unwrap();
        assert!(info.url.starts_with("data://application/dash+xml;base64,"));
        assert_eq!((info.quality.as_deref(), info.codec.as_str()), (Some("HI_RES_LOSSLESS"), "flac"));
        assert_eq!((info.bit_depth, info.sample_rate), (Some(24), 192000));
    }

    #[test]
    fn large_cover_only_accepts_tidal_images() {
        assert_eq!(large_cover("https://resources.tidal.com/images/ab/cd/320x320.jpg").as_deref(),
                   Some("https://resources.tidal.com/images/ab/cd/640x640.jpg"));
        assert_eq!(large_cover("http://localhost/images/ab/320x320.jpg"), None);
        assert_eq!(cover_url("ab-cd", 640), "https://resources.tidal.com/images/ab/cd/640x640.jpg");
    }

    fn track(id: u64) -> Value {
        json!({"id": id, "title": "T", "duration": 61, "trackNumber": 3, "explicit": true, "audioQuality": "LOSSLESS",
               "artists": [{"id": 5, "name": "A"}, {"id": 6, "name": "B"}],
               "album": {"id": 9, "title": "Al", "cover": "ab-cd"}})
    }

    #[test]
    fn incomplete_tracks_do_not_hide_the_rest_of_a_list() {
        let bare = json!({"id": 2, "title": "Removed", "album": null, "artists": [], "artist": {"id": 7, "name": "C"}});
        let list = json!({"items": [track(1), bare, {"title": "no id"}, null]});
        let tracks = parse_items(&list, parse_track);
        assert_eq!(tracks.len(), 2);
        assert_eq!((tracks[0].artist_names().as_str(), tracks[0].duration_str().as_str()), ("A, B", "1:01"));
        assert_eq!(tracks[0].album.cover_url.as_deref(), Some("https://resources.tidal.com/images/ab/cd/320x320.jpg"));
        assert_eq!((tracks[1].artist_names().as_str(), &tracks[1].album.cover_url), ("C", &None));
    }

    #[tokio::test]
    async fn long_lists_are_fetched_page_by_page() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        let path = "users/1/favorites/tracks";
        // The first page is short because Tidal leaves unavailable tracks out.
        mock.on(path, 200, json!({"limit": 1000, "totalNumberOfItems": 1500, "items": [{"created": "x", "item": track(1)}]}));
        mock.on(path, 200, json!({"limit": 1000, "totalNumberOfItems": 1500, "items": [{"created": "x", "item": track(2)}]}));
        let tracks = client(session, Quality::Lossless).get_favorite_tracks().await.unwrap();
        assert_eq!(tracks.iter().map(|t| t.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(mock.paths(), ["sessions", path, path]);
    }

    fn mixes(kinds: &[&str]) -> Value {
        let items: Vec<_> = kinds.iter().map(|k| json!({"id": format!("id-{k}"), "title": k, "subTitle": "s", "mixType": k})).collect();
        json!({"rows": [{"modules": [{"type": "MIX_LIST", "pagedList": {"items": items}}]}]})
    }

    fn mix_page(kind: &str, items: Value) -> Value {
        json!({"rows": [{"modules": [{"type": "MIX_HEADER", "mix": {}}]},
                        {"modules": [{"type": kind, "pagedList": {"items": items}}]}]})
    }

    #[tokio::test]
    async fn new_releases_finds_its_mix_or_falls_back_to_the_first() {
        for (kinds, expected) in [(vec!["DAILY_MIX", "NEW_RELEASE_MIX"], 2), (vec!["VIDEO_DAILY_MIX", "DAILY_MIX"], 1), (vec![], 0)] {
            let (session, mock, _dir) = mock_session(Some(3600)).await;
            mock.on("pages/my_collection_my_mixes", 200, mixes(&kinds));
            mock.on("pages/mix", 200, mix_page("TRACK_LIST", json!([track(1)])));
            let tracks = client(session, Quality::Lossless).get_new_releases().await.unwrap();
            assert_eq!(tracks.len(), expected.min(1));
            assert_eq!(mock.queries("pages/mix").iter().any(|q| q.contains("mixId=id-NEW_RELEASE_MIX")), expected == 2);
        }
    }

    #[tokio::test]
    async fn videos_are_left_out_of_mixes() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        mock.on("pages/my_collection_my_mixes", 200, mixes(&["VIDEO_DAILY_MIX", "DAILY_MIX"]));
        mock.on("pages/mix", 200, mix_page("VIDEO_LIST", json!([track(1)])));
        mock.on("pages/mix", 200, mix_page("MIXED_TYPES_LIST", json!([{"type": "video", "item": track(1)}, {"type": "track", "item": track(2)}])));
        let client = client(session, Quality::Lossless);
        assert_eq!(client.get_user_mixes().await.unwrap().iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["id-DAILY_MIX"]);
        assert!(client.get_mix_tracks("v").await.unwrap().is_empty());
        assert_eq!(client.get_mix_tracks("m").await.unwrap()[0].id, 2);
    }

    #[tokio::test]
    async fn playlist_ids_cannot_reach_other_endpoints() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        let client = client(session, Quality::Lossless);
        for bad in ["", "../users/1", "a/b", "a?b"] {
            assert!(client.get_playlist_tracks(bad).await.is_err());
        }
        assert!(mock.paths().is_empty());
    }
}
