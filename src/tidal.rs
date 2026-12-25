//! tidal.rs — Cliente de Tidal. La reproducción habla con la API directamente (session.rs);
//! la búsqueda y la biblioteca todavía llaman a tidal.py y parsean el JSON que devuelve.

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio::process::Command;

use crate::session::{Session, TidalError};

// ─── Calidades ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Quality {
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

// ─── Reproducción ─────────────────────────────────────────────────────────────

const COVER_BASE: &str = "https://resources.tidal.com/images/";

fn cover_url(cover_id: &str) -> String {
    format!("{COVER_BASE}{}/640x640.jpg", cover_id.replace('-', "/"))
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
    script_path:     String,
    python_path:     String,
}

impl TidalClient {
    pub fn new() -> Self {
        let script_path = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("tidal.py")))
            .filter(|p| p.exists())
            .or_else(|| std::env::current_dir().ok().map(|d| d.join("tidal.py")))
            .filter(|p| p.exists())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| "tidal.py".to_string());

        let python_path = std::env::var("TUIDAL_PYTHON_PATH").unwrap_or_else(|_| "python3".to_string());

        let session = Arc::new(Session::new(python_path.clone()));

        Self { quality: Quality::Lossless, session, script_path, python_path }
    }

    pub fn with_quality(&self, quality: Quality) -> Self {
        Self { quality, ..self.clone() }
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        // tidal.py must never refresh the token itself: two processes doing it would
        // invalidate each other's refresh token and log the user out.
        self.session.ensure_fresh().await?;
        let output = Command::new(&self.python_path)
            .arg(&self.script_path)
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| anyhow!(
                "No se pudo ejecutar python3: {e}\n¿Está tidal.py en '{}'?",
                self.script_path
            ))?;

        if !output.stderr.is_empty() {
            crate::log::log_debug("tidal.py", String::from_utf8_lossy(&output.stderr).trim());
        }

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if stdout.is_empty() {
            return Err(anyhow!("tidal.py no produjo output"));
        }
        Ok(stdout)
    }

   pub async fn get_favorite_tracks(&self) -> Result<Vec<Track>> {
        let stdout = self.run(&["fav_tracks"]).await?;
        let tracks: Vec<Track> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(tracks)
    }

    pub async fn get_favorite_albums(&self) -> Result<Vec<FavAlbum>> {
        let stdout = self.run(&["fav_albums"]).await?;
        let albums: Vec<FavAlbum> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(albums)
    }

    pub async fn get_album_tracks(&self, album_id: u64) -> Result<Vec<Track>> {
        let stdout = self.run(&["album_tracks", &album_id.to_string()]).await?;
        let tracks: Vec<Track> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(tracks)
    }

    // ── API ───────────────────────────────────────────────────────────────────

    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<Track>> {
        let limit_str = limit.to_string();
        let stdout = self.run(&["search", query, &limit_str]).await?;
        let tracks: Vec<Track> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(tracks)
    }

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
        Ok(CoverInfo { url: cover_url(id) })
    }

    pub async fn get_user_playlists(&self) -> Result<Vec<Playlist>> {
        let stdout = self.run(&["playlists"]).await?;
        let playlists: Vec<Playlist> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(playlists)
    }

    pub async fn get_playlist_tracks(&self, uuid: &str) -> Result<Vec<Track>> {
        let stdout = self.run(&["playlist_tracks", uuid]).await?;
        let tracks: Vec<Track> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(tracks)
    }

    pub async fn get_user_mixes(&self) -> Result<Vec<Mix>> {
        let stdout = self.run(&["mixes"]).await?;
        let mixes: Vec<Mix> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(mixes)
    }

    pub async fn get_mix_tracks(&self, mix_id: &str) -> Result<Vec<Track>> {
        let stdout = self.run(&["mix_tracks", mix_id]).await?;
        let tracks: Vec<Track> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(tracks)
    }

    pub async fn get_track_radio(&self, track_id: u64) -> Result<Vec<Track>> {
        let stdout = self.run(&["radio", &track_id.to_string()]).await?;
        let tracks: Vec<Track> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(tracks)
    }

    pub async fn get_new_releases(&self) -> Result<Vec<Track>> {
        let stdout = self.run(&["new_releases"]).await?;
        let tracks: Vec<Track> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("JSON error: {e}\noutput: {stdout}"))?;
        Ok(tracks)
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
        TidalClient { quality, session, ..TidalClient::new() }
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
        assert_eq!(cover_url("ab-cd"), "https://resources.tidal.com/images/ab/cd/640x640.jpg");
    }
}
