//! Состояние интерфейса, разложенное по доменам.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use slint::{Image, Rgba8Pixel, SharedPixelBuffer, Timer};
use yamusic_core::api::{target, Album, Card, Pin, Playlist, RadioStation, SearchHistoryEntry, Track};
use yamusic_core::config::Config;
use yamusic_core::data::net_store::{Data, Net};
use yamusic_core::player::trailer::Trailer;

use super::scroll_memory;

/// Активная загрузка списка треков, которую можно отменить.
pub(super) struct ListDownload {
    pub uid: String,
    pub list_key: String,
    pub stop: Arc<AtomicBool>,
    pub done: usize,
    pub total: usize,
    pub active_id: Option<String>,
}

impl ListDownload {
    pub(super) fn matches(&self, uid: &str, list_key: Option<&str>) -> bool {
        let Some(key) = list_key else { return false };
        self.uid == uid && self.list_key == Self::key(uid, key)
    }

    pub(super) fn stop_for(&self, uid: &str, list_key: Option<&str>) -> Option<&AtomicBool> {
        self.matches(uid, list_key).then_some(&self.stop)
    }

    pub(super) fn pct(&self) -> i32 {
        (self.done * 100).checked_div(self.total).map_or(0, |p| p.min(100) as i32)
    }

    pub(super) fn key(uid: &str, key: &str) -> String {
        if key == "likes" { target::playlist(uid, 3) } else { key.to_string() }
    }
}

/// Живое пятно «Моей волны»: что уже отправлено потоку анимации, повторно одно и то же не шлётся.
#[derive(Default)]
pub(super) struct VibeAnim {
    pub handle: Option<crate::vibe::Vibe>,
    pub mounted: bool,
    pub visible: Option<bool>,
    pub playing: Option<bool>,
    pub palette: Option<crate::vibe::Palette>,
    /// Трек и был ли он лайкнут: лайк того же трека — вспышка, как у оригинала.
    pub like: Option<(String, bool)>,
    /// Кадры не успевали: до перезапуска остаётся неподвижная картинка.
    pub failed: bool,
    /// Видимая часть холста в пикселях счёта; нули — страница её ещё не сообщила.
    pub crop: [usize; 4],
}

#[derive(Default)]
pub(super) struct NavState {
    pub history: Vec<scroll_memory::Visit>,
    pub forward: Vec<scroll_memory::Visit>,
}

#[derive(Default)]
pub(super) struct WaveUiState {
    pub wheel: Vec<yamusic_core::api::WheelItem>,
    /// Для какой волны загружено колесо; None — ещё не грузили.
    pub wheel_seeds: Option<Vec<String>>,
    /// Настройки «Моей волны», выбранные здесь (seeds `setting…`).
    pub tune_seeds: Vec<String>,
    /// Волны в Коллекции, ключи — `api::wave_key`.
    pub liked: HashSet<String>,
    /// Пункты меню волны, чей запрос ещё идёт: повторный клик по ним ничего не делает.
    pub busy: HashSet<&'static str>,
    /// Настройки «Моей волны» с сервера, выбранный вариант в каждой группе и картинки вариантов.
    pub tune: Vec<(yamusic_core::api::WaveSettingGroup, usize, Vec<Image>)>,
    /// Фото исполнителя для «Моей волны» как пришло; `cutout_gen` растёт с каждой сменой фото.
    pub cutout_raw: Option<SharedPixelBuffer<Rgba8Pixel>>,
    pub cutout_gen: u64,
    /// С какой доли высоты фото растворять его низ — сообщает раскладка страницы волны.
    pub cutout_from: Option<f32>,
    /// Фото растворяется в фоне: следующий расчёт — когда закончится этот.
    pub cutout_busy: bool,
    pub blob_src: Option<SharedPixelBuffer<Rgba8Pixel>>,
    pub blob_requested: bool,
    pub vibe_key: Option<(bool, Option<[u8; 3]>)>,
    pub vibe: VibeAnim,
}

#[derive(Default)]
pub(super) struct CollectionState {
    pub pins: Vec<Pin>,
    /// Когда закрепы последний раз сверялись с сервером: их могли поменять в другом клиенте.
    pub pins_checked: Option<Instant>,
    pub playlists: Vec<Playlist>,
    pub albums: Vec<Album>,
    pub shown: Option<Arc<Data>>,
    /// Ширина карточек, под которую взяты обложки, и прежняя: её обложки видны, пока грузятся новые.
    pub card_w: [f32; 2],
    pub pl_tab: usize,
    pub album_tab: usize,
    pub liked_albums: HashSet<String>,
    pub liked_playlists: HashSet<String>,
    pub entity_likes: HashMap<(&'static str, String), EntityLike>,
    pub saved_entities: HashMap<(&'static str, String), bool>,
    pub playlist_card_menu: Option<(String, String)>,
}

#[derive(Default)]
pub(super) struct ListState {
    pub key: Option<String>,
    pub shown: Option<Arc<Data>>,
    pub view: Vec<usize>,
    pub download_states: HashMap<String, i32>,
    /// Только что созданный плейлист: когда откроется, сразу править название.
    pub rename_key: Option<String>,
    /// Аккаунт и ключ списка, для которого можно отменить загрузку.
    pub download: Option<ListDownload>,
}

#[derive(Default)]
pub(super) struct ArtistState {
    pub key: Option<String>,
    pub shown: Option<Arc<Data>>,
    pub tracks: Vec<Track>,
    pub liked: HashSet<String>,
    /// None, пока список не пришёл с сервера.
    pub disliked: Option<HashSet<String>>,
    pub pending_artist_marks: HashMap<String, EntityLike<ArtistMark>>,
    pub saved_artist_marks: HashMap<String, ArtistMark>,
}

#[derive(Default)]
pub(super) struct SearchState {
    pub shown: Option<Arc<Data>>,
    pub results_key: Option<String>,
    pub results_shown: Option<Arc<Data>>,
    pub results: Vec<Track>,
    pub timer: Option<Timer>,
    pub chart: Vec<Track>,
    pub history: Vec<SearchHistoryEntry>,
}

#[derive(Default)]
pub(super) struct BrowseState {
    /// «Смотреть всё»: ключ страницы, её вкладки и выбранная вкладка.
    pub grid_key: Option<String>,
    pub grid_titles: HashMap<String, String>,
    pub grid: Vec<(String, Vec<Card>)>,
    pub grid_tab: usize,
    /// Лендинг по скелету («Жанры», «Эпохи»): id скелета.
    pub landing_key: Option<String>,
    pub cards: HashMap<String, Vec<Card>>,
}

#[derive(Default)]
pub(super) struct MenuState {
    pub track: Option<Track>,
    pub playlists: Vec<Playlist>,
    /// Картинка, у которой открыли меню «Скопировать изображение».
    pub image: Option<slint::Image>,
}

pub(super) struct LyricsState {
    pub for_key: Option<String>,
    pub track: Option<String>,
    pub lines: Vec<yamusic_core::api::SyncLine>,
    /// Текст без меток времени: все строки видны, прокрутка свободная.
    pub is_static: bool,
    pub target: i32,
    pub wheel_timer: Option<Timer>,
    pub mouse_timer: Option<Timer>,
}

impl Default for LyricsState {
    fn default() -> Self {
        Self {
            for_key: None,
            track: None,
            lines: Vec::new(),
            is_static: false,
            target: -1,
            wheel_timer: None,
            mouse_timer: None,
        }
    }
}

#[derive(Default)]
pub(super) struct PlaybackUiState {
    pub queue_ids: Vec<String>,
    pub trailer: Option<Trailer>,
    pub plays_sent: u64,
    /// Последняя ошибка плеера: одно и то же сообщение показываем один раз.
    pub error: Option<String>,
}

/// Станции «Радио» классического интерфейса.
#[derive(Default)]
pub(super) struct RadioState {
    pub stations: Option<Vec<RadioStation>>,
    pub tiles: Vec<RadioStation>,
    pub requested: bool,
    pub shown: bool,
    /// Жанр, чьи поджанры открыты.
    pub genre: Option<String>,
}

#[derive(Default)]
pub(super) struct ClassicState {
    pub radio: RadioState,
    /// Порядок «Альбомов» и «Исполнителей»: `albums` → `title`.
    pub sort: HashMap<String, String>,
}

pub(super) struct State {
    pub cfg: Config,
    pub dark: bool,
    pub uid: String,
    pub net: Option<Net>,
    /// Поколение сессии входа: отсекает запоздалые ответы после выхода или смены аккаунта.
    pub auth_gen: u64,
    pub refreshing_token: bool,
    pub refresh_retry: Option<Instant>,
    pub auth_expired: bool,
    pub last_refresh_check: Option<Instant>,
    /// Пока пользователь ничего не включил, плеер показывается пустым — как в официальном приложении.
    pub started: bool,
    pub last_audio_output_error: Option<Instant>,
    pub plus_warned: bool,
    pub likes_private: bool,
    pub track_id: Option<String>,
    pub toast_timer: Option<Timer>,
    /// Включённые серверные эксперименты оригинала (`WebNext…` с группой `on`).
    pub experiments: HashSet<String>,
    pub nav: NavState,
    pub wave: WaveUiState,
    pub collection: CollectionState,
    pub list: ListState,
    pub artist: ArtistState,
    pub search: SearchState,
    pub browse: BrowseState,
    pub menu: MenuState,
    pub lyrics: LyricsState,
    pub playback: PlaybackUiState,
    pub classic: ClassicState,
}

impl State {
    pub(super) fn new(cfg: Config, dark: bool) -> Self {
        Self {
            cfg,
            dark,
            uid: String::new(),
            net: None,
            auth_gen: 0,
            refreshing_token: false,
            refresh_retry: None,
            auth_expired: false,
            last_refresh_check: None,
            started: false,
            last_audio_output_error: None,
            plus_warned: false,
            likes_private: false,
            track_id: None,
            toast_timer: None,
            experiments: HashSet::new(),
            nav: NavState::default(),
            wave: WaveUiState::default(),
            collection: CollectionState::default(),
            list: ListState::default(),
            artist: ArtistState::default(),
            search: SearchState::default(),
            browse: BrowseState::default(),
            menu: MenuState::default(),
            lyrics: LyricsState::default(),
            playback: PlaybackUiState::default(),
            classic: ClassicState::default(),
        }
    }

    pub(super) fn download_stop(&self) -> Option<&AtomicBool> {
        self.list.shown.as_ref()?;
        self.list.download.as_ref()?.stop_for(&self.uid, self.list.key.as_deref())
    }

    /// Полный сброс данных и кэшей текущей сессии при выходе или протухании входа.
    pub(super) fn reset_session(&mut self) {
        self.auth_gen = self.auth_gen.wrapping_add(1);
        self.refreshing_token = false;
        self.refresh_retry = None;
        self.auth_expired = false;
        self.last_refresh_check = None;
        self.net = None;
        self.started = false;
        self.plus_warned = false;
        self.likes_private = false;
        self.uid.clear();
        self.track_id = None;
        self.experiments.clear();
        self.nav = NavState::default();
        self.collection = CollectionState::default();
        if let Some(dl) = self.list.download.take() {
            dl.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.list = ListState::default();
        self.artist = ArtistState::default();
        self.search = SearchState::default();
        self.browse = BrowseState::default();
        self.menu = MenuState::default();
        self.lyrics = LyricsState::default();
        self.playback = PlaybackUiState::default();
        self.classic.radio = RadioState::default();
        self.wave.wheel.clear();
        self.wave.wheel_seeds = None;
        self.wave.tune_seeds.clear();
        self.wave.liked.clear();
        self.wave.busy.clear();
        self.wave.tune.clear();
        self.wave.cutout_raw = None;
        self.wave.cutout_gen = self.wave.cutout_gen.wrapping_add(1);
        self.wave.vibe_key = None;
    }
}

#[derive(Clone, Copy)]
pub(super) struct EntityLike<T = bool> {
    pub(super) confirmed: T,
    pub(super) desired: T,
}

impl<T: Copy + PartialEq> EntityLike<T> {
    pub(super) fn complete(&mut self, sent: T, success: bool) -> Option<T> {
        if success { self.confirmed = sent; }
        if self.desired == sent && !success { self.desired = self.confirmed; }
        (self.desired != self.confirmed).then_some(self.desired)
    }
}

#[cfg(test)]
#[test]
fn repeated_entity_clicks_settle_on_the_last_choice() {
    let mut pending = EntityLike { confirmed: false, desired: false };
    assert_eq!(pending.complete(true, true), Some(false));
    assert_eq!(pending.complete(false, false), None);
    assert!(pending.desired && pending.confirmed);
}

pub(super) fn merge_entity_likes(kind: &'static str, fresh: &mut std::collections::HashSet<String>,
    saved: &HashMap<(&'static str, String), bool>, pending_likes: &mut HashMap<(&'static str, String), EntityLike>) {
    for ((k, key), &confirmed) in saved {
        if *k == kind {
            if confirmed { fresh.insert(key.clone()); } else { fresh.remove(key); }
        }
    }
    for ((k, id), pending) in pending_likes {
        if *k == kind {
            let key = if kind == "playlists" { format!("playlist:{id}") } else { id.clone() };
            pending.confirmed = fresh.contains(&key);
            if pending.desired { fresh.insert(key); } else { fresh.remove(&key); }
        }
    }
}

#[cfg(test)]
#[test]
fn stale_snapshot_cannot_erase_confirmed_like_during_unlike() {
    let id = ("albums", String::from("1"));
    let saved = HashMap::from([(id.clone(), true)]);
    let mut pending = HashMap::from([(id.clone(), EntityLike { confirmed: true, desired: false })]);
    let mut snapshot = Default::default();
    merge_entity_likes("albums", &mut snapshot, &saved, &mut pending);
    assert!(snapshot.is_empty());
    let like = pending.get_mut(&id).unwrap();
    assert_eq!(like.complete(false, false), None);
    assert!(like.desired);
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ArtistMark { Like, Dislike, Neutral }

impl ArtistMark {
    // При снятии реакции API выбирается по последнему подтверждённому состоянию.
    pub(super) fn request(self, previous: Self) -> (bool, bool) {
        let remove = self == Self::Neutral;
        let dislike = (if remove { previous } else { self }) == Self::Dislike;
        (dislike, remove)
    }
}

#[cfg(test)]
#[test]
fn artist_dislike_waits_for_the_like_and_restores_it_on_error() {
    use ArtistMark::*;
    let mut reaction = EntityLike { confirmed: Neutral, desired: Dislike };
    assert_eq!(reaction.complete(Like, true), Some(Dislike));
    assert_eq!(reaction.desired, Dislike);
    assert_eq!(reaction.complete(Dislike, false), None);
    assert_eq!(reaction.desired, Like);
    assert_eq!(Neutral.request(Dislike), (true, true));
    assert_eq!(Neutral.request(Like), (false, true));
}

impl State {
    pub(super) fn remote_artist_mark(&self, id: &str) -> ArtistMark {
        if self.artist.liked.contains(id) { ArtistMark::Like }
        else if self.artist.disliked.as_ref().is_some_and(|ids| ids.contains(id)) { ArtistMark::Dislike }
        else { ArtistMark::Neutral }
    }

    pub(super) fn artist_mark(&self, id: &str) -> ArtistMark {
        self.artist.pending_artist_marks.get(id).map(|p| p.desired)
            .or_else(|| self.artist.saved_artist_marks.get(id).copied())
            .unwrap_or_else(|| self.remote_artist_mark(id))
    }
}

#[test]
fn token_renewal_keeps_pending_likes_but_logout_invalidates_the_old_snapshot() {
    use yamusic_core::api::Api;
    let mut st = State::new(Config::default(), false);
    let first = Net::new(Api::new("old"), "A".into(), Arc::new(|| {}));
    st.net = Some(first.clone());
    st.uid = first.uid.clone();
    let snapshot = st.auth_gen;
    let key = ("albums", "1".to_string());
    st.collection.entity_likes.insert(key.clone(), EntityLike { confirmed: false, desired: true });
    st.net = Some(first.renewed(Api::new("fresh")));
    let active = st.net.as_ref().filter(|n| n.same_session(&first)).unwrap();
    assert_eq!(active.api.token(), "fresh");
    assert_eq!(st.collection.entity_likes.get_mut(&key).unwrap().complete(true, true), None);
    assert_eq!(st.auth_gen, snapshot);

    st.reset_session();
    assert_ne!(st.auth_gen, snapshot);
    assert!(st.net.is_none() && st.uid.is_empty() && st.collection.entity_likes.is_empty());
    let second = Net::new(Api::new("second"), "B".into(), Arc::new(|| {}));
    assert!(!second.same_session(&first));
}
