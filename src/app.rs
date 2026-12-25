use crate::media_controls::TuidalMediaControls;
use crate::player::{EndReason, Player, PlayerBackend, PlayerState, TrackInfo};
use crate::i18n::Lang;
use crate::session::{write_private, BrowserLogin, TidalError};
use crate::tidal::{large_cover, Quality, TidalClient, Track, Artist, Album, StreamInfo, CoverInfo, Playlist, Mix, FavAlbum};
use serde::Deserialize as DeserializeAttr;
use tokio::sync::mpsc::UnboundedSender;
use image::DynamicImage;
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::picker::Picker;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// What tuidal remembers between starts. Fields missing from the file keep their default.
#[derive(Debug, Clone, PartialEq, DeserializeAttr, Serialize)]
#[serde(default)]
pub struct AppConfig {
    pub lang:    Lang,
    pub quality: Quality,
    pub volume:  u8,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self { lang: Lang::Es, quality: Quality::Lossless, volume: 85 }
    }
}

impl AppConfig {
    fn path() -> Option<PathBuf> {
        // Tests must not read or change the user's own settings.
        if cfg!(test) { return None; }
        dirs::config_dir().map(|d| d.join("tidal-tui").join("config.json"))
    }
    fn load(path: Option<&Path>) -> Self {
        path.and_then(|p| fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }
    fn save(&self, path: &Path) -> std::io::Result<()> {
        write_private(path, &serde_json::to_string_pretty(self)?)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputMode {
    Normal,
    Search,
}

/// The login on screen, if any.
pub enum LoginPrompt {
    /// Browser login: the user pastes back the address they end up on.
    Browser { login: BrowserLogin, input: String, invalid: bool, checking: bool },
    /// Code login: a background task waits for the approval.
    Code { url: String, code: String, task: tokio::task::AbortHandle },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tab {
    Search,
    Queue,
    Now,
    Library,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CollectionView {
    Tracks,
    Albums,
}

pub enum AppEvent {
    SearchDone(Result<Vec<Track>, String>),
    StreamReady { track: Track, info: StreamInfo, queue_index: usize, generation: u64 },
    StreamError(String),
    BrowserLoginStarted(BrowserLogin),
    LoginAddressInvalid,
    AuthStarted { url: String, code: String, auth_task: tokio::task::AbortHandle },
    AuthDone,
    AuthError(String),
    SessionChecked(bool),
    CoverReady { info: CoverInfo, image: DynamicImage, generation: u64 },
    CoverError { generation: u64 },
    LibraryLoaded { playlists: Vec<Playlist>, mixes: Vec<Mix> },
    PlaylistTracksLoaded(Vec<Track>),
    RadioTracksLoaded(Vec<Track>),
    FavTracksLoaded(Vec<Track>),
    FavAlbumsLoaded(Vec<FavAlbum>),
    PlayerTimePos { generation: u64, secs: f64 },
    PlayerEnded { generation: u64, reason: EndReason },
    PlayerExited { generation: u64, success: bool },
    ApiCmd(ApiCommand),
}

pub enum ApiCommand {
    PlayPause,
    Stop,
    Next,
    Prev,
    VolumeUp,
    VolumeDown,
    VolumeSet(u8),
    SeekForward,
    SeekBackward,
    SeekTo(u64),
    PlayTrack(ApiTrack),
    StartRadio(Option<u64>),
    ToggleShuffle,
    CycleRepeat,
}

#[derive(Debug, Clone, DeserializeAttr)]
pub struct ApiTrack {
    pub id:       u64,
    pub title:    String,
    pub artist:   String,
    pub album:    String,
    pub duration: u64,
    pub cover_url: Option<String>,
    pub audio_quality: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode { Off, One, #[default] All }

#[derive(Clone, Default, Serialize)]
pub struct ApiStatus {
    pub state:         String,
    pub track_id:      Option<u64>,
    pub title:         Option<String>,
    pub artist:        Option<String>,
    pub album:         Option<String>,
    pub duration:      Option<u64>,
    pub elapsed:       u64,
    pub volume:        u8,
    pub progress:      f64,
    pub bit_depth:     Option<u32>,
    pub sample_rate:   Option<u32>,
    pub codec:         Option<String>,
    pub cover_url:     Option<String>,
    pub shuffle:       bool,
    pub repeat:        RepeatMode,
    pub authenticated: bool,
    pub queue:         Vec<Track>,
    pub queue_index:   Option<usize>,
}

pub struct App {
    pub tidal:        TidalClient,
    pub player:       Player,
    pub input_mode:   InputMode,
    pub active_tab:   Tab,

    pub search_input:   String,
    pub search_cursor:  usize,
    pub search_results: Vec<Track>,
    pub queue:          Vec<Track>,

    pub selected:    usize,
    pub queue_index: Option<usize>,

    pub authenticated:    bool,
    pub session_checking: bool,
    pub status_msg:       String,
    pub loading:          bool,
    pub auto_advance:     bool,
    pub should_quit:      bool,
    pub show_help:        bool,
    pub api_dirty:        bool,
    pub shared_quality:   Arc<RwLock<Quality>>,

    pub login:       Option<LoginPrompt>,

    pub event_tx: Option<UnboundedSender<AppEvent>>,

    pub cover_info:       Option<CoverInfo>,
    pub cover_image:      Option<DynamicImage>,
    pub cover_proto:      Option<StatefulProtocol>,
    pub picker:           Option<Picker>,
    pub current_track_id:  Option<u64>,
    pub stream_generation: u64,
    pub playback_ended_gen: Option<u64>,

    pub playlists:        Vec<Playlist>,
    pub mixes:            Vec<Mix>,
    pub library_selected: usize,
    pub fav_albums:          Vec<FavAlbum>,
    pub fav_album_selected:  usize,
    pub collection_view:     CollectionView,

    pub lang:    Lang,
    saved_config: AppConfig,
    config_path:  Option<PathBuf>,
    pub shuffle: bool,
    pub repeat:  RepeatMode,
    pub media_controls: Option<TuidalMediaControls>,
}

impl App {
    pub fn new() -> Self {
        let config_path = AppConfig::path();
        let config = AppConfig::load(config_path.as_deref());
        let tidal = TidalClient::new().with_quality(config.quality);
        let shared_quality = Arc::new(RwLock::new(tidal.quality));
        Self {
            tidal,
            player:           Player::new(config.volume),
            input_mode:       InputMode::Normal,
            active_tab:       Tab::Search,
            search_input:     String::new(),
            search_cursor:    0,
            search_results:   Vec::new(),
            queue:            Vec::new(),
            selected:         0,
            queue_index:      None,
            authenticated:    false,
            session_checking: false,
            status_msg:       String::new(),
            loading:          false,
            auto_advance:     false,
            should_quit:      false,
            show_help:        false,
            api_dirty:        true,
            shared_quality,
            login:            None,
            event_tx:         None,
            cover_info:       None,
            cover_image:      None,
            cover_proto:      None,
            picker:           None,
            current_track_id: None,
            stream_generation: 0,
            playback_ended_gen: None,
            playlists:        Vec::new(),
            mixes:            Vec::new(),
            library_selected: 0,
            fav_albums:         Vec::new(),
            fav_album_selected: 0,
            collection_view:    CollectionView::Tracks,
            lang:               config.lang,
            saved_config:       config,
            config_path,
            shuffle:            false,
            repeat:             RepeatMode::All,
            media_controls:     None,
        }
    }

    pub fn check_ipc(&mut self, ok: bool) {
        if !ok {
            self.status_msg = self.lang.strings().status_ffplay_no_ipc.to_string();
        }
    }

    pub fn cycle_lang(&mut self) {
        self.lang = self.lang.cycle();
        self.status_msg = self.lang.lang_changed();
    }

    /// Saves the settings if any of them changed, whether by key or through the HTTP API.
    pub fn save_config_if_changed(&mut self) {
        let config = AppConfig { lang: self.lang, quality: self.tidal.quality, volume: self.player.volume };
        if config == self.saved_config { return; }
        if let Some(path) = &self.config_path
            && let Err(e) = config.save(path)
        {
            crate::log::log_debug("config", &format!("could not save the settings: {e}"));
        }
        // Also after a failure: the next change tries again, rather than every tick.
        self.saved_config = config;
    }

    fn tx(&self) -> UnboundedSender<AppEvent> {
        self.event_tx.clone().expect("event_tx no inicializado")
    }

    pub fn update_media_controls(&mut self) {
        if let Some(ref mut mc) = self.media_controls {
            if let Some(info) = &self.player.current {
                let cover_url = self.cover_info.as_ref().map(|c| c.url.as_str());
                mc.update_metadata(
                    &info.title,
                    &info.artist,
                    &info.album,
                    Some(info.duration as f64),
                    cover_url,
                );
            }
            mc.update_playback_status(
                self.player.state == PlayerState::Playing,
                self.player.elapsed.as_secs_f64()
            );
        }
    }

    pub fn handle_event(&mut self, event: AppEvent) {
        let mut mark_dirty = true;
        match event {
            AppEvent::SearchDone(Ok(results)) => {
                self.status_msg = if results.is_empty() {
                    self.lang.strings().status_no_results.to_string()
                } else {
                    self.lang.results_count(results.len())
                };
                self.search_results = results;
                self.selected       = 0;
                self.active_tab     = Tab::Search;
                self.loading        = false;
            }
            AppEvent::SearchDone(Err(e)) => {
                self.status_msg = self.lang.search_error(&e);
                self.loading    = false;
            }
            AppEvent::StreamReady { track, info, queue_index, generation } => {
                if generation != self.stream_generation { return; }
                self.queue_index      = Some(queue_index);
                self.current_track_id = Some(track.id);
                let ti = TrackInfo {
                    title:       track.title.clone(),
                    artist:      track.artist_names(),
                    album:       track.album.title.clone(),
                    duration:    track.duration,
                    bit_depth:   info.bit_depth,
                    sample_rate: info.sample_rate,
                    codec:       info.codec.clone(),
                    quality:     info.quality.clone(),
                };
                let requested = self.tidal.quality.as_api_str();
                self.status_msg = if let Some(served) = info.quality.as_deref()
                    && served != requested
                {
                    let req_label = self.tidal.quality.label();
                    let got_label = Quality::from_api_str(served).map(|q| q.label()).unwrap_or(served);
                    self.lang.quality_downgraded(req_label, got_label)
                } else {
                    String::new()
                };
                self.player.play(&info.url, ti, generation, self.tx());
                self.loading      = false;
                self.auto_advance = true;
                self.load_cover_bg(track.id, track.album.cover_url.as_deref().and_then(large_cover), generation);
            }
            AppEvent::StreamError(e) => {
                self.status_msg = self.lang.stream_error(&e);
                self.loading    = false;
            }
            AppEvent::BrowserLoginStarted(login) => {
                self.close_login();
                self.status_msg = match open::that(&login.url) {
                    Ok(())  => self.lang.strings().status_browser_login.to_string(),
                    Err(e) => self.lang.browser_failed(&e.to_string(), &login.url),
                };
                self.login = Some(LoginPrompt::Browser {
                    login, input: String::new(), invalid: false, checking: false,
                });
                self.loading = false;
            }
            AppEvent::LoginAddressInvalid => {
                if let Some(LoginPrompt::Browser { input, invalid, checking, .. }) = &mut self.login {
                    input.clear();
                    *invalid  = true;
                    *checking = false;
                }
            }
            AppEvent::AuthStarted { url, code, auth_task } => {
                self.close_login();
                let url_to_open = if url.starts_with("http://") || url.starts_with("https://") {
                    url.clone()
                } else {
                    format!("https://{}", url)
                };
                if let Err(e) = open::that(&url_to_open) {
                    self.status_msg = self.lang.browser_failed(&e.to_string(), &url);
                } else {
                    self.status_msg = self.lang.browser_opened(&code);
                }
                self.login   = Some(LoginPrompt::Code { url, code, task: auth_task });
                self.loading = false;
            }
            AppEvent::AuthDone => {
                self.close_login();
                self.authenticated = true;
                self.status_msg    = self.lang.strings().status_auth_done.to_string();
                self.loading       = false;
            }
            AppEvent::AuthError(e) => {
                self.close_login();
                self.status_msg = self.lang.auth_error(&e);
                self.loading    = false;
            }
            AppEvent::SessionChecked(ok) => {
                self.session_checking = false;
                self.loading = false;
                if ok {
                    self.authenticated = true;
                    self.status_msg = self.lang.strings().status_session_active.to_string();
                } else {
                    self.authenticated = false;
                    self.status_msg = self.lang.strings().status_press_l.to_string();
                }
            }
            AppEvent::CoverReady { info, image, generation } => {
                if generation != self.stream_generation {
                    return;
                }
                self.cover_info    = Some(info);
                self.cover_image   = Some(image);
                self.cover_proto   = None;
            }
            AppEvent::CoverError { generation } => {
                if generation != self.stream_generation {
                    return;
                }
                self.cover_image = None;
                self.cover_proto = None;
            }
            AppEvent::LibraryLoaded { playlists, mixes } => {
                self.playlists        = playlists;
                self.mixes            = mixes;
                self.collection_view  = CollectionView::Tracks;
                self.library_selected = 0;
                self.active_tab       = Tab::Library;
                self.loading          = false;
                self.status_msg       = self.lang.library_loaded(self.playlists.len(), self.mixes.len());
            }
            AppEvent::PlaylistTracksLoaded(tracks) => {
                self.queue       = tracks;
                self.queue_index = None;
                self.selected    = 0;
                self.active_tab  = Tab::Queue;
                self.loading     = false;
                self.status_msg  = self.lang.tracks_loaded(self.queue.len());
            }
            AppEvent::RadioTracksLoaded(tracks) => {
                self.queue       = tracks;
                self.queue_index = None;
                self.selected    = 0;
                self.active_tab  = Tab::Queue;
                self.loading     = false;
                self.status_msg  = self.lang.tracks_loaded(self.queue.len());
                if !self.queue.is_empty() {
                    let track = self.queue[0].clone();
                    self.stream_track_bg(track, 0);
                }
            }
            AppEvent::FavTracksLoaded(tracks) => {
                self.queue       = tracks;
                self.queue_index = None;
                self.selected    = 0;
                self.active_tab  = Tab::Queue;
                self.loading     = false;
                self.status_msg  = self.lang.fav_tracks_loaded(self.queue.len());
            }
            AppEvent::FavAlbumsLoaded(albums) => {
                self.fav_albums         = albums;
                self.fav_album_selected = 0;
                self.collection_view    = CollectionView::Albums;
                self.active_tab         = Tab::Library;
                self.loading            = false;
                self.status_msg         = self.lang.fav_albums_loaded(self.fav_albums.len());
            }
            AppEvent::PlayerTimePos { generation, secs } => {
                mark_dirty = false;
                if generation == self.stream_generation {
                    self.player.set_elapsed_from_ipc(secs);
                }
            }
            AppEvent::PlayerEnded { generation, reason } => {
                if generation != self.stream_generation {
                    return;
                }
                self.playback_ended_gen = Some(generation);
                self.player.mark_stopped();
                match reason {
                    EndReason::Eof => {
                        if self.auto_advance {
                            self.auto_advance = false;
                            self.play_next_bg();
                        }
                    }
                    EndReason::Error => {
                        self.auto_advance = false;
                        self.status_msg = self.lang.strings().status_playback_error.to_string();
                    }
                    EndReason::Other => {}
                }
            }
            AppEvent::PlayerExited { generation, success } => {
                if generation != self.stream_generation
                    || self.playback_ended_gen == Some(generation)
                {
                    return;
                }
                let was_ffplay = self.player.backend == PlayerBackend::Ffplay;
                self.player.mark_stopped();
                if was_ffplay && success && self.auto_advance {
                    self.auto_advance = false;
                    self.play_next_bg();
                } else if !success {
                    self.auto_advance = false;
                    self.status_msg = self.lang.strings().status_playback_error.to_string();
                }
            }
            AppEvent::ApiCmd(cmd) => match cmd {
                ApiCommand::PlayPause => {
                    let ok = self.player.toggle_pause();
                    self.check_ipc(ok);
                }
                ApiCommand::Stop => {
                    self.auto_advance = false;
                    self.player.stop();
                }
                ApiCommand::Next         => { self.play_next_bg(); }
                ApiCommand::Prev         => { self.play_prev_bg(); }
                ApiCommand::VolumeUp => {
                    let ok = self.player.volume_up();
                    self.check_ipc(ok);
                }
                ApiCommand::VolumeDown => {
                    let ok = self.player.volume_down();
                    self.check_ipc(ok);
                }
                ApiCommand::VolumeSet(v) => {
                    let ok = self.player.set_volume(v);
                    self.check_ipc(ok);
                }
                ApiCommand::SeekForward => {
                    let ok = self.player.seek_forward();
                    self.check_ipc(ok);
                }
                ApiCommand::SeekBackward => {
                    let ok = self.player.seek_backward();
                    self.check_ipc(ok);
                }
                ApiCommand::SeekTo(secs) => {
                    let ok = self.player.seek_to(secs);
                    self.check_ipc(ok);
                }
                ApiCommand::ToggleShuffle => self.toggle_shuffle(),
                ApiCommand::CycleRepeat   => self.cycle_repeat(),
                ApiCommand::PlayTrack(api_track) => {
                    let track = Track {
                        id:            api_track.id,
                        title:         api_track.title.clone(),
                        duration:      api_track.duration,
                        track_number:  None,
                        artists:       vec![Artist { id: 0, name: api_track.artist.clone() }],
                        album:         Album { id: 0, title: api_track.album, cover_url: api_track.cover_url },
                        audio_quality: api_track.audio_quality,
                        explicit:      None,
                    };
                    if !self.queue.iter().any(|t| t.id == track.id) {
                        self.queue.push(track.clone());
                    }
                    let qi = self.queue.iter().position(|t| t.id == track.id).unwrap_or(0);
                    self.stream_track_bg(track, qi);
                }
                ApiCommand::StartRadio(track_id) => {
                    let id = track_id.or(self.current_track_id);
                    if let Some(tid) = id {
                        self.loading = true;
                        self.status_msg = self.lang.strings().status_loading_radio.to_string();
                        let tx = self.tx();
                        let client = self.tidal.clone();
                        tokio::spawn(async move {
                            match client.get_track_radio(tid).await {
                                Ok(tracks) => { let _ = tx.send(AppEvent::RadioTracksLoaded(tracks)); }
                                Err(e)     => { let _ = tx.send(AppEvent::StreamError(e.to_string())); }
                            }
                        });
                    }
                }
            },
        }
        if mark_dirty {
            self.api_dirty = true;
        }
        self.update_media_controls();
    }

    pub fn do_search_bg(&mut self) {
        if !self.authenticated {
            self.status_msg = self.lang.strings().status_login_required.to_string();
            return;
        }
        if self.search_input.is_empty() { return; }
        self.loading    = true;
        self.status_msg = self.lang.searching(&self.search_input.clone());
        let tx      = self.tx();
        let query   = self.search_input.clone();
        let client = self.tidal.clone();
tokio::spawn(async move {
            let result = client.search(&query, 20).await.map_err(|e| e.to_string());
            let _ = tx.send(AppEvent::SearchDone(result));
        });
    }

    pub fn play_selected_bg(&mut self) {
        if !self.authenticated {
            self.status_msg = self.lang.strings().status_login_required_short.to_string();
            return;
        }
        let track = match self.active_tab {
            Tab::Search  => self.search_results.get(self.selected).cloned(),
            Tab::Queue   => self.queue.get(self.selected).cloned(),
            Tab::Now     => return,
            Tab::Library => return,
        };
        let Some(track) = track else { return };
        let queue_index = if self.active_tab == Tab::Search {
            if !self.queue.iter().any(|t| t.id == track.id) {
                self.queue.push(track.clone());
            }
            self.queue.iter().position(|t| t.id == track.id).unwrap_or(0)
        } else {
            self.selected
        };
        self.stream_track_bg(track, queue_index);
    }

    pub fn next_queue_index(&self) -> Option<usize> {
        if self.queue.is_empty() {
            return None;
        }
        if self.repeat == RepeatMode::One {
            return Some(self.queue_index.unwrap_or(0));
        }
        if self.shuffle {
            return Some(self.random_queue_index());
        }
        match self.queue_index {
            Some(i) if i + 1 < self.queue.len() => Some(i + 1),
            _ => match self.repeat {
                RepeatMode::Off => None,
                _ => Some(0),
            },
        }
    }

    pub fn play_next_bg(&mut self) {
        let Some(next) = self.next_queue_index() else {
            return;
        };
        let track = self.queue[next].clone();
        self.stream_track_bg(track, next);
    }

    fn random_queue_index(&self) -> usize {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as usize;
        let seed = nanos ^ (self.player.elapsed.as_nanos() as usize);
        if self.queue.len() <= 1 { return 0; }
        let candidate = seed % self.queue.len();
        if Some(candidate) == self.queue_index {
            (candidate + 1) % self.queue.len()
        } else {
            candidate
        }
    }

    pub fn play_prev_bg(&mut self) {
        if self.queue.is_empty() { return; }
        let prev = match self.queue_index {
            Some(i) if i > 0 => i - 1,
            _ => self.queue.len().saturating_sub(1),
        };
        let track = self.queue[prev].clone();
        self.stream_track_bg(track, prev);
    }

    fn stream_track_bg(&mut self, track: Track, queue_index: usize) {
        self.auto_advance       = false;
        self.stream_generation += 1;
        self.playback_ended_gen = None;
        let generation = self.stream_generation;
        self.loading     = true;
        self.status_msg  = self.lang.loading_stream(&track.title.clone());
        self.cover_image = None;
        self.cover_info  = None;
        self.cover_proto = None;
        self.player.stop();
        let tx      = self.tx();
        let client = self.tidal.clone();
tokio::spawn(async move {
            match client.get_stream_info(track.id).await {
                Ok(info) => { let _ = tx.send(AppEvent::StreamReady { track, info, queue_index, generation }); }
                Err(e)   => { let _ = tx.send(AppEvent::StreamError(e.to_string())); }
            }
        });
    }

    fn load_cover_bg(&mut self, track_id: u64, cover_url_hint: Option<String>, generation: u64) {
        let tx      = self.tx();
        let client = self.tidal.clone();
        tokio::spawn(async move {
            let cover_info = match cover_url_hint {
                Some(url) => CoverInfo { url },
                _ => {
                    match client.get_cover(track_id).await {
                        Ok(c)  => c,
                        Err(_) => {
                            let _ = tx.send(AppEvent::CoverError { generation });
                            return;
                        }
                    }
                }
            };
            let image_bytes = match reqwest::get(&cover_info.url).await {
                Ok(r) => match r.bytes().await {
                    Ok(b)  => b,
                    Err(_) => {
                        let _ = tx.send(AppEvent::CoverError { generation });
                        return;
                    }
                },
                Err(_) => {
                    let _ = tx.send(AppEvent::CoverError { generation });
                    return;
                }
            };
            match image::load_from_memory(&image_bytes) {
                Ok(img) => {
                    let _ = tx.send(AppEvent::CoverReady {
                        info: cover_info,
                        image: img,
                        generation,
                    });
                }
                Err(_) => {
                    let _ = tx.send(AppEvent::CoverError { generation });
                }
            }
        });
    }

    pub fn check_session_bg(&mut self) {
        self.session_checking = true;
        self.loading = true;
        self.status_msg = self.lang.strings().status_session_loading.to_string();
        let tx = self.tx();
        let client = self.tidal.clone();
        tokio::spawn(async move {
            let ok = client.session.check().await.is_ok();
            let _ = tx.send(AppEvent::SessionChecked(ok));
        });
    }

    pub fn cancel_login(&mut self) {
        self.close_login();
        self.loading = false;
        self.status_msg = self.lang.strings().status_login_cancelled.to_string();
    }

    fn close_login(&mut self) {
        if let Some(LoginPrompt::Code { task, .. }) = self.login.take() {
            task.abort();
        }
    }

    pub fn start_browser_login_bg(&mut self) {
        self.loading    = true;
        self.status_msg = self.lang.strings().status_starting_login.to_string();
        let tx     = self.tx();
        let client = self.tidal.clone();
        tokio::spawn(async move {
            let _ = tx.send(match client.session.start_browser_login().await {
                Ok(login) => AppEvent::BrowserLoginStarted(login),
                Err(e)    => AppEvent::AuthError(e.to_string()),
            });
        });
    }

    /// Adds typed or pasted text to the login address.
    pub fn login_input(&mut self, text: &str) {
        if let Some(LoginPrompt::Browser { input, invalid, checking: false, .. }) = &mut self.login {
            input.extend(text.chars().filter(|c| !c.is_whitespace() && !c.is_control()));
            *invalid = false;
        }
    }

    pub fn login_backspace(&mut self) {
        if let Some(LoginPrompt::Browser { input, checking: false, .. }) = &mut self.login {
            input.pop();
        }
    }

    pub fn login_clear(&mut self) {
        if let Some(LoginPrompt::Browser { input, checking: false, .. }) = &mut self.login {
            input.clear();
        }
    }

    pub fn submit_login_bg(&mut self) {
        let tx     = self.tx();
        let client = self.tidal.clone();
        let Some(LoginPrompt::Browser { login, input, checking, .. }) = &mut self.login else { return };
        if *checking || input.is_empty() { return; }
        *checking = true;
        let (login, pasted) = (login.clone(), input.clone());
        tokio::spawn(async move {
            let _ = tx.send(match client.session.finish_browser_login(&login, &pasted).await {
                Ok(())                           => AppEvent::AuthDone,
                Err(TidalError::BadLoginAddress) => AppEvent::LoginAddressInvalid,
                Err(e)                           => AppEvent::AuthError(e.to_string()),
            });
        });
    }

    pub fn start_login_bg(&mut self) {
        self.loading    = true;
        self.status_msg = self.lang.strings().status_starting_login.to_string();
        let tx      = self.tx();
        let client = self.tidal.clone();
        tokio::spawn(async move {
            match client.session.start_login().await {
                Ok(login) => {
                    let (url, code) = (login.url.clone(), login.user_code.clone());
                    let task_tx = tx.clone();
                    let auth_task = tokio::spawn(async move {
                        let _ = task_tx.send(match client.session.finish_login(&login).await {
                            Ok(())  => AppEvent::AuthDone,
                            Err(e) => AppEvent::AuthError(e.to_string()),
                        });
                    })
                    .abort_handle();
                    let _ = tx.send(AppEvent::AuthStarted { url, code, auth_task });
                }
                Err(e) => { let _ = tx.send(AppEvent::AuthError(e.to_string())); }
            }
        });
    }

    pub fn load_library_bg(&mut self) {
        if !self.authenticated { return; }
        self.loading    = true;
        self.status_msg = self.lang.strings().status_loading_lib.to_string();
        let tx      = self.tx();
        let client = self.tidal.clone();
tokio::spawn(async move {
            let _ = tx.send(match tokio::join!(client.get_user_playlists(), client.get_user_mixes()) {
                (Err(e), Err(_)) => AppEvent::StreamError(e.to_string()),
                (playlists, mixes) => AppEvent::LibraryLoaded {
                    playlists: playlists.unwrap_or_default(),
                    mixes:     mixes.unwrap_or_default(),
                },
            });
        });
    }

    pub fn load_playlist_tracks_bg(&mut self, uuid: String) {
        self.loading    = true;
        self.status_msg = self.lang.strings().status_loading_playlist.to_string();
        let tx      = self.tx();
        let client = self.tidal.clone();
tokio::spawn(async move {
            match client.get_playlist_tracks(&uuid).await {
                Ok(tracks) => { let _ = tx.send(AppEvent::PlaylistTracksLoaded(tracks)); }
                Err(e)     => { let _ = tx.send(AppEvent::StreamError(e.to_string())); }
            }
        });
    }

    pub fn load_mix_tracks_bg(&mut self, mix_id: String) {
        self.loading    = true;
        self.status_msg = self.lang.strings().status_loading_mix.to_string();
        let tx      = self.tx();
        let client = self.tidal.clone();
tokio::spawn(async move {
            match client.get_mix_tracks(&mix_id).await {
                Ok(tracks) => { let _ = tx.send(AppEvent::PlaylistTracksLoaded(tracks)); }
                Err(e)     => { let _ = tx.send(AppEvent::StreamError(e.to_string())); }
            }
        });
    }

    pub fn load_new_releases_bg(&mut self) {
        self.loading    = true;
        self.status_msg = self.lang.strings().status_loading_new_releases.to_string();
        let tx      = self.tx();
        let client = self.tidal.clone();
tokio::spawn(async move {
            match client.get_new_releases().await {
                Ok(tracks) => { let _ = tx.send(AppEvent::RadioTracksLoaded(tracks)); }
                Err(e)     => { let _ = tx.send(AppEvent::StreamError(e.to_string())); }
            }
        });
    }

    pub fn library_select_enter(&mut self) {
        // Si esta   en vista de álbumes favoritos
        if self.collection_view == CollectionView::Albums {
            if let Some(album) = self.fav_albums.get(self.fav_album_selected) {
                let id    = album.id;
                let title = album.title.clone();
                self.load_album_tracks_bg(id, title);
            }
            return;
        }
        // Vista normal: playlists y mixes
        let total_playlists = self.playlists.len();
        if self.library_selected < total_playlists {
            let uuid = self.playlists[self.library_selected].uuid.clone();
            self.load_playlist_tracks_bg(uuid);
        } else {
            let mix_idx = self.library_selected - total_playlists;
            if let Some(mix) = self.mixes.get(mix_idx) {
                let mix_id = mix.id.clone();
                self.load_mix_tracks_bg(mix_id);
            }
        }
    }

    pub fn set_quality(&mut self, q: Quality) {
        self.tidal.quality = q;
        if let Ok(mut shared) = self.shared_quality.write() {
            *shared = q;
        }
        self.status_msg = self.lang.quality_changed(q.label());
    }

    pub fn toggle_shuffle(&mut self) {
        self.shuffle = !self.shuffle;
        self.status_msg = self.lang.shuffle_status(self.shuffle);
    }

    pub fn cycle_repeat(&mut self) {
        self.repeat = match self.repeat {
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
            RepeatMode::Off => RepeatMode::All,
        };
        self.status_msg = self.lang.repeat_status(&self.repeat);
    }

    pub fn update_api_status_tick(&self, s: &mut ApiStatus) {
        s.state = match self.player.state {
            PlayerState::Playing => "playing",
            PlayerState::Paused  => "paused",
            PlayerState::Stopped => "stopped",
        }.to_string();
        s.elapsed  = self.player.elapsed.as_secs();
        s.progress = self.player.progress();
        s.volume   = self.player.volume;
    }

    fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
        s.char_indices().nth(char_idx).map(|(b, _)| b).unwrap_or(s.len())
    }

    pub fn search_insert(&mut self, c: char) {
        let byte_idx = Self::char_to_byte_idx(&self.search_input, self.search_cursor);
        self.search_input.insert(byte_idx, c);
        self.search_cursor += 1;
    }

    pub fn search_backspace(&mut self) {
        if self.search_cursor == 0 {
            return;
        }
        self.search_cursor -= 1;
        let byte_idx = Self::char_to_byte_idx(&self.search_input, self.search_cursor);
        self.search_input.remove(byte_idx);
    }

    pub fn search_delete(&mut self) {
        let len = self.search_input.chars().count();
        if self.search_cursor >= len {
            return;
        }
        let byte_idx = Self::char_to_byte_idx(&self.search_input, self.search_cursor);
        self.search_input.remove(byte_idx);
    }

    pub fn search_clear(&mut self) {
        self.search_input.clear();
        self.search_cursor = 0;
    }

    pub fn search_delete_word(&mut self) {
        if self.search_cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.search_input.chars().collect();
        let mut new_cursor = self.search_cursor.min(chars.len());
        while new_cursor > 0 && chars[new_cursor - 1].is_whitespace() {
            new_cursor -= 1;
        }
        while new_cursor > 0 && !chars[new_cursor - 1].is_whitespace() {
            new_cursor -= 1;
        }
        let start_b = Self::char_to_byte_idx(&self.search_input, new_cursor);
        let end_b = Self::char_to_byte_idx(&self.search_input, self.search_cursor);
        self.search_input.replace_range(start_b..end_b, "");
        self.search_cursor = new_cursor;
    }

    pub fn search_move_left(&mut self) {
        self.search_cursor = self.search_cursor.saturating_sub(1);
    }

    pub fn search_move_right(&mut self) {
        let len = self.search_input.chars().count();
        if self.search_cursor < len {
            self.search_cursor += 1;
        }
    }

    pub fn search_home(&mut self) {
        self.search_cursor = 0;
    }

    pub fn search_end(&mut self) {
        self.search_cursor = self.search_input.chars().count();
    }

    pub fn next_tab(&mut self) {
        self.active_tab = match self.active_tab {
            Tab::Search  => Tab::Queue,
            Tab::Queue   => Tab::Now,
            Tab::Now     => Tab::Library,
            Tab::Library => {
                self.collection_view = CollectionView::Tracks; // resetear al salir
                Tab::Search
            }
        };
        self.selected = 0;
    }

    pub fn current_list_len(&self) -> usize {
        match self.active_tab {
            Tab::Search  => self.search_results.len(),
            Tab::Queue   => self.queue.len(),
            Tab::Now     => 0,
            Tab::Library => {
                if self.collection_view == CollectionView::Albums {
                    self.fav_albums.len()
                } else {
                    self.playlists.len() + self.mixes.len()
                }
            }
        }
    }

    pub fn next_track(&mut self) {
        let len = self.current_list_len();
        if len > 0 { self.selected = (self.selected + 1) % len; }
    }

    pub fn prev_track(&mut self) {
        let len = self.current_list_len();
        if len > 0 {
            self.selected = if self.selected == 0 { len - 1 } else { self.selected - 1 };
        }
    }

    pub fn load_fav_tracks_bg(&mut self) {
        if !self.authenticated { return; }
        self.loading    = true;
        self.status_msg = self.lang.strings().status_loading_fav_tracks.to_string();
        let tx      = self.tx();
        let client = self.tidal.clone();
tokio::spawn(async move {
            match client.get_favorite_tracks().await {
                Ok(t)  => { let _ = tx.send(AppEvent::FavTracksLoaded(t)); }
                Err(e) => { let _ = tx.send(AppEvent::StreamError(e.to_string())); }
            }
        });
    }

    pub fn load_fav_albums_bg(&mut self) {
        if !self.authenticated { return; }
        self.loading    = true;
        self.status_msg = self.lang.strings().status_loading_fav_albums.to_string();
        let tx      = self.tx();
        let client = self.tidal.clone();
tokio::spawn(async move {
            match client.get_favorite_albums().await {
                Ok(a)  => { let _ = tx.send(AppEvent::FavAlbumsLoaded(a)); }
                Err(e) => { let _ = tx.send(AppEvent::StreamError(e.to_string())); }
            }
        });
    }

    pub fn api_status_snapshot(&self) -> ApiStatus {
        use crate::player::PlayerState;
        let state = match self.player.state {
            PlayerState::Playing => "playing",
            PlayerState::Paused  => "paused",
            PlayerState::Stopped => "stopped",
        }.to_string();
        let (title, artist, album, duration, bit_depth, sample_rate, codec) =
            self.player.current.as_ref().map(|ti| (
                Some(ti.title.clone()),
                Some(ti.artist.clone()),
                Some(ti.album.clone()),
                Some(ti.duration),
                ti.bit_depth,
                Some(ti.sample_rate),
                Some(ti.codec.clone()),
            )).unwrap_or_default();
        ApiStatus {
            state,
            track_id:      self.current_track_id,
            title,
            artist,
            album,
            duration,
            elapsed:       self.player.elapsed.as_secs(),
            volume:        self.player.volume,
            progress:      self.player.progress(),
            bit_depth,
            sample_rate,
            codec,
            cover_url:     self.cover_info.as_ref().map(|c| c.url.clone()),
            shuffle:       self.shuffle,
            repeat:        self.repeat.clone(),
            authenticated: self.authenticated,
            queue:         self.queue.clone(),
            queue_index:   self.queue_index,
        }
    }

    pub fn load_album_tracks_bg(&mut self, album_id: u64, album_title: String) {
        self.loading    = true;
        self.status_msg = self.lang.loading_album(&album_title.clone());
        let tx      = self.tx();
        let client = self.tidal.clone();
tokio::spawn(async move {
            match client.get_album_tracks(album_id).await {
                Ok(tracks) => { let _ = tx.send(AppEvent::PlaylistTracksLoaded(tracks)); }
                Err(e)     => { let _ = tx.send(AppEvent::StreamError(e.to_string())); }
            }
        });
    }

    pub fn start_radio_bg(&mut self) {
        if !self.authenticated {
            self.status_msg = self.lang.strings().status_login_required_short.to_string();
            return;
        }
        // Get track ID from selection or current playing
        let track_id = match self.active_tab {
            Tab::Search => self.search_results.get(self.selected).map(|t| t.id),
            Tab::Queue  => self.queue.get(self.selected).map(|t| t.id),
            Tab::Now    => self.current_track_id,
            Tab::Library => None,
        };

        let Some(tid) = track_id else { return };
        
        self.loading = true;
        self.status_msg = self.lang.strings().status_loading_radio.to_string();
        let tx = self.tx();
        let client = self.tidal.clone();
        
        tokio::spawn(async move {
            match client.get_track_radio(tid).await {
                Ok(tracks) => { let _ = tx.send(AppEvent::RadioTracksLoaded(tracks)); }
                Err(e)     => { let _ = tx.send(AppEvent::StreamError(e.to_string())); }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn sample_track(id: u64) -> Track {
        Track {
            id,
            title: format!("Track {id}"),
            duration: 180,
            track_number: Some(1),
            artists: vec![Artist { id: 1, name: "Artist".to_string() }],
            album: Album { id: 1, title: "Album".to_string(), cover_url: None },
            audio_quality: Some("LOSSLESS".to_string()),
            explicit: Some(false),
        }
    }

    fn setup_playing_app() -> (App, mpsc::UnboundedReceiver<AppEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut app = App::new();
        app.event_tx = Some(tx);
        app.queue = vec![sample_track(1), sample_track(2)];
        app.queue_index = Some(0);
        app.stream_generation = 1;
        app.auto_advance = true;
        app.player.backend = PlayerBackend::Mpv;
        app.player.state = PlayerState::Playing;
        (app, rx)
    }

    #[tokio::test]
    async fn stale_player_events_are_ignored() {
        let (mut app, _rx) = setup_playing_app();
        app.handle_event(AppEvent::PlayerEnded {
            generation: 0,
            reason: EndReason::Eof,
        });
        assert_eq!(app.stream_generation, 1);
        assert!(app.auto_advance);

        app.handle_event(AppEvent::PlayerExited {
            generation: 0,
            success: false,
        });
        assert_eq!(app.stream_generation, 1);
        assert!(app.auto_advance);
    }

    #[tokio::test]
    async fn eof_followed_by_exited_advances_once() {
        let (mut app, _rx) = setup_playing_app();
        app.handle_event(AppEvent::PlayerEnded {
            generation: 1,
            reason: EndReason::Eof,
        });
        assert_eq!(app.stream_generation, 2);
        assert!(!app.auto_advance);

        app.handle_event(AppEvent::PlayerExited {
            generation: 1,
            success: true,
        });
        assert_eq!(app.stream_generation, 2);
    }

    #[tokio::test]
    async fn player_error_does_not_advance() {
        let (mut app, _rx) = setup_playing_app();
        app.handle_event(AppEvent::PlayerEnded {
            generation: 1,
            reason: EndReason::Error,
        });
        assert_eq!(app.stream_generation, 1);
        assert!(!app.auto_advance);
        assert_eq!(app.status_msg, app.lang.strings().status_playback_error);
    }

    #[tokio::test]
    async fn ffplay_clean_exit_advances_once() {
        let (mut app, _rx) = setup_playing_app();
        app.player.backend = PlayerBackend::Ffplay;
        app.handle_event(AppEvent::PlayerExited {
            generation: 1,
            success: true,
        });
        assert_eq!(app.stream_generation, 2);
        assert!(!app.auto_advance);
    }

    #[tokio::test]
    async fn pasting_a_wrong_address_keeps_the_browser_login_open() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (session, _mock, _dir) = crate::session::tests::mock_session(None).await;
        let mut app = App::new();
        app.event_tx = Some(tx);
        app.authenticated = true;
        app.login = Some(LoginPrompt::Browser {
            login: session.start_browser_login().await.unwrap(),
            input: String::new(), invalid: false, checking: false,
        });
        app.login_input("https://tidal.com/ android\n/login\r\n");
        app.submit_login_bg();
        app.login_input("ignored while checking");
        app.handle_event(rx.recv().await.unwrap());
        let Some(LoginPrompt::Browser { input, invalid, checking, .. }) = &app.login else {
            panic!("the login closed");
        };
        assert!(input.is_empty() && *invalid && !*checking);
        app.handle_event(AppEvent::AuthDone);
        assert!(app.login.is_none() && app.authenticated);
    }

    #[test]
    fn search_cursor_editing_handles_multibyte_and_word_delete() {
        let mut app = App::new();
        for ch in "café română".chars() {
            app.search_insert(ch);
        }
        assert_eq!(app.search_input, "café română");
        assert_eq!(app.search_cursor, 11);

        app.search_move_left();
        app.search_backspace(); // deletes 'n' before trailing 'ă'
        assert_eq!(app.search_input, "café româă");
        assert_eq!(app.search_cursor, 9);

        app.search_end();
        app.search_delete_word();
        assert_eq!(app.search_input, "café ");
        assert_eq!(app.search_cursor, 5);

        app.search_home();
        app.search_delete(); // deletes 'c'
        assert_eq!(app.search_input, "afé ");
        assert_eq!(app.search_cursor, 0);

        app.search_clear();
        assert_eq!(app.search_input, "");
        assert_eq!(app.search_cursor, 0);
    }

    #[test]
    fn next_queue_index_respects_repeat_and_shuffle() {
        let mut app = App::new();
        app.queue = vec![sample_track(1), sample_track(2), sample_track(3)];
        app.queue_index = Some(2);

        app.repeat = RepeatMode::All;
        app.shuffle = false;
        assert_eq!(app.next_queue_index(), Some(0));

        app.repeat = RepeatMode::Off;
        assert_eq!(app.next_queue_index(), None);

        app.repeat = RepeatMode::One;
        assert_eq!(app.next_queue_index(), Some(2));

        app.repeat = RepeatMode::All;
        app.shuffle = true;
        let idx = app.next_queue_index().unwrap();
        assert!(idx < 3);
        assert_ne!(idx, 2);
    }

    #[test]
    fn library_loaded_resets_albums_view_and_selection() {
        let mut app = App::new();
        app.collection_view = CollectionView::Albums;
        app.library_selected = 4;

        app.handle_event(AppEvent::LibraryLoaded {
            playlists: vec![],
            mixes: vec![],
        });
        assert_eq!(app.collection_view, CollectionView::Tracks);
        assert_eq!(app.library_selected, 0);
        assert_eq!(app.active_tab, Tab::Library);
    }

    #[test]
    fn cover_ready_ignores_stale_generation() {
        let mut app = App::new();
        app.stream_generation = 5;

        let img = DynamicImage::new_rgb8(2, 2);
        app.handle_event(AppEvent::CoverReady {
            info: CoverInfo { url: "https://stale.example/cover.jpg".to_string() },
            image: img.clone(),
            generation: 4,
        });
        assert!(app.cover_info.is_none());
        assert!(app.cover_image.is_none());

        app.handle_event(AppEvent::CoverReady {
            info: CoverInfo { url: "https://current.example/cover.jpg".to_string() },
            image: img,
            generation: 5,
        });
        assert_eq!(
            app.cover_info.as_ref().map(|c| c.url.as_str()),
            Some("https://current.example/cover.jpg")
        );
        assert!(app.cover_image.is_some());
    }

    #[test]
    fn settings_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("tuidal-config-{}", std::process::id()));
        let path = dir.join("config.json");
        let mut app = App::new();
        app.config_path = Some(path.clone());
        app.save_config_if_changed();
        assert!(!path.exists(), "nothing changed, so nothing is written");

        app.set_quality(Quality::HiResLossless);
        app.handle_event(AppEvent::ApiCmd(ApiCommand::VolumeSet(100)));
        app.save_config_if_changed();
        let loaded = AppConfig::load(Some(&path));
        assert_eq!((loaded.quality, loaded.volume), (Quality::HiResLossless, 100));

        // The file written by older versions only had the language.
        fs::write(&path, r#"{"lang": "En"}"#).unwrap();
        let old = AppConfig::load(Some(&path));
        assert_eq!(old, AppConfig { lang: Lang::En, ..AppConfig::default() });
        fs::write(&path, "{ broken").unwrap();
        assert_eq!(AppConfig::load(Some(&path)), AppConfig::default());
        fs::remove_dir_all(dir).unwrap();
    }
}
