//! Данные страниц: грузятся в фоне по ключу, пока грузятся свежие — показываются старые.

use crate::api::target;
use crate::api::{Album, Api, Artist, ArtistFull, Collection, Lyrics, Playlist, Res, Search, SearchLanding, Track};
use crate::config::log;
use crate::player::{After, Cmd, ListKind, Player, Source};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone)]
pub struct ListData {
    pub kind: ListKind,
    pub title: String,
    pub covers: Vec<String>,
    pub tracks: Vec<Track>,
    pub playlist: Option<Playlist>,
    pub album: Option<Album>,
    /// Полный список «Популярных треков» исполнителя.
    pub artist: Option<Artist>,
}

#[derive(Clone)]
pub enum Data {
    Search(Search),
    Artist(ArtistFull),
    SearchLanding(SearchLanding),
    List(ListData),
    Playlists(Vec<Playlist>),
    Lyrics(Lyrics),
    Collection(Collection),
    Skeleton(crate::api::landing::Skeleton),
    Block(crate::api::landing::LBlock),
    History(Vec<crate::api::history::Day>),
}

struct Slot {
    data: Option<Result<Arc<Data>, String>>,
    loading: bool,
    refresh_again: bool,
    at: Instant,
}

impl Slot {
    fn finish_load(&mut self, res: Result<Arc<Data>, String>) -> bool {
        // Запрос начался до изменения коллекции. Его снимок уже устарел даже при пустом кэше.
        if std::mem::take(&mut self.refresh_again) { return false; }
        match (&self.data, res) {
            (Some(Ok(_)), Err(_)) => {}
            (_, res) => self.data = Some(res),
        }
        self.loading = false;
        true
    }

    fn edit(&mut self) -> Option<&mut Data> {
        self.refresh_again |= self.loading;
        self.data.as_mut()?.as_mut().ok().map(Arc::make_mut)
    }
}

fn set_track_liked(tracks: &mut Vec<Track>, track: &Track, liked: bool) -> bool {
    match (liked, tracks.iter().position(|t| t.id == track.id)) {
        (true, None) => tracks.insert(0, track.clone()),
        (false, Some(i)) => { tracks.remove(i); }
        _ => return false,
    }
    true
}

struct Cache {
    slots: HashMap<String, Slot>,
    api: Api,
    epoch: u64,
    auth_failed: bool,
}
pub type Toast = Arc<Mutex<Option<(String, Instant)>>>;
pub type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct Net {
    pub api: Api,
    pub uid: String,
    store: Arc<Mutex<Cache>>,
    notify: Notify,
    pub toast: Toast,
}

fn fetch(api: &Api, uid: &str, key: &str) -> Res<Data> {
    let (kind, arg) = key.split_once(':').unwrap_or((key, ""));
    match kind {
        "search" => {
            let (t, text) = arg.split_once(':').unwrap_or(("all", arg));
            api.search(text, t).map(Data::Search)
        }
        "artist" => api.artist_full(arg).map(Data::Artist),
        "search-landing" => api.search_landing().map(Data::SearchLanding),
        "album" => api.album(arg).map(|(a, tracks)| {
            Data::List(ListData {
                kind: ListKind::Album,
                title: a.title.clone(),
                covers: a.cover.iter().cloned().collect(),
                tracks,
                playlist: None,
                album: Some(a),
                artist: None,
            })
        }),
        "playlist" => {
            let (owner, k) = arg.split_once(':').ok_or("плохой ключ плейлиста")?;
            api.playlist(owner, k).map(|(p, tracks)| {
                Data::List(ListData {
                    kind: ListKind::Playlist,
                    title: p.title.clone(),
                    covers: p.covers.clone(),
                    tracks,
                    playlist: Some(p),
                    album: None,
                    artist: None,
                })
            })
        }
        "likes" => api.liked_tracks(uid).map(|tracks| {
            Data::List(ListData {
                kind: ListKind::Likes,
                title: "Мне нравится".into(),
                covers: api.likes_cover(uid).into_iter().collect(),
                tracks,
                playlist: None,
                album: None,
                artist: None,
            })
        }),
        "dislikes" => {
            let ids = api.disliked_ids(uid)?;
            let tracks = if ids.is_empty() { Vec::new() } else { api.tracks(&ids)? };
            Ok(Data::List(ListData {
                kind: ListKind::Tracks,
                title: "Мои дизлайки".into(),
                covers: Vec::new(),
                tracks,
                playlist: None,
                album: None,
                artist: None,
            }))
        }
        "new-episodes" => api.new_episodes().map(|(title, tracks)| {
            Data::List(ListData {
                kind: ListKind::Tracks,
                title: if title.is_empty() { "Новые выпуски".into() } else { title },
                covers: Vec::new(),
                tracks,
                playlist: None,
                album: None,
                artist: None,
            })
        }),
        "artist-tracks" | "familiar" => {
            let info = api.get_raw(&format!("/artists/{arg}/info"))?;
            let a = info.get("artist").and_then(crate::api::parse_artist).ok_or("нет данных об исполнителе")?;
            let familiar = kind == "familiar";
            Ok(Data::List(ListData {
                kind: ListKind::Artist,
                title: if familiar { "Знакомое вам".into() } else { a.name.clone() },
                covers: a.cover.iter().cloned().collect(),
                tracks: if familiar { api.artist_familiar(arg)? } else { api.artist_tracks(arg)? },
                playlist: None,
                album: None,
                artist: Some(a),
            }))
        }
        "playlists" => api.playlists(uid).map(Data::Playlists),
        "lyrics" => api.lyrics(arg).map(Data::Lyrics),
        "collection" => {
            let count = if crate::api::CLASSIC.load(std::sync::atomic::Ordering::Relaxed) { 500 } else { 8 };
            api.collection(uid, count).map(Data::Collection)
        }
        "history" => crate::api::history::load(api).map(Data::History),
        "skeleton" if arg == "classic-main" || arg == "classic-books" => {
            use crate::api::landing_classic::{parse, BOOKS, MAIN};
            if let Err(e) = api.load_genres() {
                crate::config::log(format!("genres: {e}"));
            }
            api.classic_landing(if arg == "classic-main" { MAIN } else { BOOKS }).map(|v| Data::Skeleton(parse(&v)))
        }
        "skeleton" if arg.starts_with("classic-tags:") => {
            let tree = &arg["classic-tags:".len()..];
            api.classic_landing(crate::api::landing_classic::METATAGS).map(|v| Data::Skeleton(crate::api::landing_classic::parse_tree(&v, tree)))
        }
        "skeleton" if arg.starts_with("classic-tag:") => {
            let tag = &arg["classic-tag:".len()..];
            api.classic_landing(&format!("/metatags/{tag}")).map(|v| Data::Skeleton(crate::api::landing_classic::parse_metatag(&v)))
        }
        "skeleton" => {
            let v = api.get_raw(&format!("/landing/skeleton/{arg}?showWizard=false"))?;
            let tabs = v
                .pointer("/blocks")
                .and_then(|b| b.as_array())
                .and_then(|a| a.iter().find_map(|b| b.pointer("/data/source/uri").and_then(|u| u.as_str()).filter(|u| u.ends_with("/tabs"))))
                .and_then(|u| api.get_raw(u).ok());
            Ok(Data::Skeleton(crate::api::landing::parse_skeleton(&v, tabs.as_ref())))
        }
        "lblock" => {
            let (kind, uri) = arg.split_once('|').ok_or("плохой ключ блока")?;
            api.get_raw(uri).map(|v| Data::Block(crate::api::landing::parse_block(kind, &v)))
        }
        _ => Err(format!("неизвестный ключ {key}")),
    }
}

impl Net {
    pub fn same_session(&self, other: &Net) -> bool {
        Arc::ptr_eq(&self.store, &other.store)
    }

    pub fn new(api: Api, uid: String, notify: Notify) -> Self {
        let cache = Cache { slots: HashMap::new(), api: api.clone(), epoch: 0, auth_failed: false };
        Net { api, uid, store: Arc::new(Mutex::new(cache)), notify, toast: Default::default() }
    }

    /// Запросы с прежним токеном не должны заполнять новый кэш или снова вызывать вход.
    /// Уже отправленные реакции относятся к тому же сеансу.
    pub fn renewed(&self, api: Api) -> Self {
        let mut cache = self.store.lock().unwrap();
        cache.epoch = cache.epoch.wrapping_add(1);
        cache.slots.clear();
        cache.auth_failed = false;
        cache.api = api.clone();
        Self { api, ..self.clone() }
    }

    /// Вернуть true один раз, если фоновый запрос получил HTTP 401.
    pub fn take_auth_failed(&self) -> bool {
        std::mem::take(&mut self.store.lock().unwrap().auth_failed)
    }

    /// None — ещё грузится.
    pub fn get(&self, key: &str) -> Option<Result<Arc<Data>, String>> {
        let mut cache = self.store.lock().unwrap();
        let st = &mut cache.slots;
        if let Some(s) = st.get_mut(key) {
            s.at = Instant::now();
            return s.data.clone();
        }
        st.insert(key.to_string(), Slot { data: None, loading: true, refresh_again: false, at: Instant::now() });
        if st.len() > 80 {
            let oldest = st.iter().filter(|(_, s)| !s.loading).min_by_key(|(_, s)| s.at).map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                st.remove(&k);
            }
        }
        drop(cache);
        self.load(key);
        None
    }

    /// Есть ли ключ в кэше (загружен или грузится), без запроса.
    pub fn peek(&self, key: &str) -> Option<()> {
        self.store.lock().unwrap().slots.contains_key(key).then_some(())
    }

    pub fn refresh(&self, key: &str) {
        let mut cache = self.store.lock().unwrap();
        let st = &mut cache.slots;
        match st.get_mut(key) {
            Some(s) if s.loading => { s.refresh_again = true; return; }
            Some(s) => s.loading = true,
            None => return,
        }
        drop(cache);
        self.load(key);
    }

    /// Обновляем «Мне нравится» и коллекцию в том порядке, в каком сервер подтвердил лайки.
    pub fn like_saved(&self, track: &Track, liked: bool) {
        self.update_likes(track, liked, true);
    }

    /// Выкинуть ключ из кэша: при следующем открытии загрузится заново.
    pub fn forget(&self, key: &str) {
        self.store.lock().unwrap().slots.remove(key);
    }

    pub fn dislike_saved(&self, track: &Track) {
        self.forget("dislikes");
        // Дизлайк мог относиться к треку, у которого вообще не было лайка.
        self.update_likes(track, false, false);
    }

    fn update_likes(&self, track: &Track, liked: bool, toggled_like: bool) {
        let mut cache = self.store.lock().unwrap();
        let store = &mut cache.slots;
        for key in ["likes", "collection"] {
            if store.get(key).is_some_and(|s| !s.loading && matches!(s.data, Some(Err(_)))) {
                store.remove(key);
            }
        }
        let full = match store.get_mut("likes").and_then(Slot::edit) {
            Some(Data::List(list)) => {
                let changed = set_track_liked(&mut list.tracks, track, liked);
                Some((changed, list.tracks.iter().take(8).cloned().collect::<Vec<_>>()))
            }
            _ => None,
        };
        let mut refill = false;
        if let Some(Data::Collection(c)) = store.get_mut("collection").and_then(Slot::edit) {
            let was_visible = c.likes_preview.iter().any(|t| t.id == track.id);
            let changed = full.as_ref().map_or(toggled_like, |(changed, _)| *changed);
            if liked && !was_visible && changed {
                c.likes_count += 1;
            } else if !liked && (changed || was_visible) {
                c.likes_count = c.likes_count.saturating_sub(1);
            }
            if let Some((_, preview)) = full {
                c.likes_preview = preview;
            } else {
                set_track_liked(&mut c.likes_preview, track, liked);
                c.likes_preview.truncate(8);
                refill = !liked && (!was_visible || c.likes_preview.len() < c.likes_count.min(8) as usize);
            }
        }
        let refill = refill.then(|| (cache.epoch, cache.api.clone()));
        drop(cache);
        (self.notify)();
        if let Some((epoch, api)) = refill {
            if let Ok((count, tracks)) = api.collection_likes() {
                let mut cache = self.store.lock().unwrap();
                if cache.epoch != epoch { return; }
                if let Some(Data::Collection(c)) = cache.slots.get_mut("collection").and_then(Slot::edit) {
                    c.likes_count = count;
                    c.likes_preview = tracks;
                }
                drop(cache);
                (self.notify)();
            }
        }
    }

    fn load(&self, key: &str) {
        let (uid, store, notify, key) = (self.uid.clone(), self.store.clone(), self.notify.clone(), key.to_string());
        let (api, epoch) = {
            let cache = store.lock().unwrap();
            (cache.api.clone(), cache.epoch)
        };
        std::thread::spawn(move || loop {
            let res = fetch(&api, &uid, &key).map(Arc::new);
            let mut cache = store.lock().unwrap();
            if cache.epoch != epoch { return; }
            if let Err(e) = &res {
                log(format!("{key}: {e}"));
                cache.auth_failed |= crate::api::is_auth_error(e);
            }
            let Some(slot) = cache.slots.get_mut(&key) else { return };
            if !slot.finish_load(res) { continue; }
            drop(cache);
            notify();
            break;
        });
    }

    pub fn say(&self, msg: impl Into<String>) {
        *self.toast.lock().unwrap() = Some((msg.into(), Instant::now()));
        (self.notify)();
    }

    /// «Слушать» у исполнителя: все его треки по кругу, начиная с `start`.
    pub fn play_artist(&self, player: &Player, id: &str, name: &str, start: Option<String>) {
        let (api, player, id, name, me) = (self.api.clone(), player.clone(), id.to_string(), name.to_string(), self.clone());
        let request = player.begin_source_request();
        std::thread::spawn(move || match api.artist_tracks(&id) {
            _ if !player.is_current_request(request) => {}
            Ok(tracks) => {
                let start = match start {
                    Some(id) => match tracks.iter().position(|track| track.id == id) {
                        Some(index) => index,
                        None => return me.say("Выбранный трек не найден в списке исполнителя"),
                    },
                    None => 0,
                };
                if player.send_for_request(request, Cmd::PlayList {
                    source: Source::List { kind: ListKind::Artist, id, title: name },
                    tracks,
                    start,
                    after: After::Loop,
                }) { player.send_for_request(request, Cmd::Resume); }
            }
            Err(e) => me.say(format!("Не удалось загрузить треки исполнителя: {e}")),
        });
    }

    /// `what` — название для тоста: трек, альбом или плейлист целиком.
    pub fn add_to_playlist(&self, pl: &Playlist, tracks: Vec<Track>, what: String) {
        let (me, pl) = (self.clone(), pl.clone());
        std::thread::spawn(move || match me.api.add_to_playlist(&me.uid, &pl.kind, &tracks) {
            Ok(()) => {
                me.say(format!("«{what}» добавлен в «{}»", pl.title));
                me.refresh(&target::playlist(&pl.uid, &pl.kind));
                me.refresh("playlists");
            }
            Err(e) => me.say(format!("Не удалось добавить в плейлист: {e}")),
        });
    }

    /// Очистить историю поиска на сервере и в кэше стартового поиска.
    pub fn clear_search_history(&self) {
        let me = self.clone();
        std::thread::spawn(move || match me.api.clear_search_history(&me.uid) {
            Ok(()) => {
                {
                    let mut store = me.store.lock().unwrap();
                    if let Some(Data::SearchLanding(l)) = store.slots.get_mut("search-landing").and_then(Slot::edit) {
                        l.history.clear();
                    }
                }
                me.say("История удалена");
            }
            Err(e) => me.say(format!("Не удалось очистить историю: {e}")),
        });
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_first_load_is_not_restored_after_a_failed_refresh() {
        let mut slot = Slot { data: None, loading: true, refresh_again: false, at: Instant::now() };
        assert!(slot.edit().is_none());
        let old = Collection { likes_count: 1, ..Default::default() };
        assert!(!slot.finish_load(Ok(Arc::new(Data::Collection(old)))));
        assert!(slot.finish_load(Err("offline".into())));
        assert!(matches!(slot.data, Some(Err(_))));
    }

    #[test]
    fn saved_like_updates_open_and_cached_favorites() {
        let track = |i: u32| crate::api::parse_track(&serde_json::json!({"id": i, "title": format!("Track {i}")})).unwrap();
        let tracks: Vec<_> = (1..=12).map(track).collect();
        let net = Net::new(Api::new(""), "test".into(), Arc::new(|| {}));
        let slot = |data| Slot { data: Some(Ok(Arc::new(data))), loading: false, refresh_again: false, at: Instant::now() };
        let collection = Collection { likes_count: 12, likes_preview: tracks[..8].to_vec(), ..Default::default() };
        let list = ListData { kind: ListKind::Likes, title: String::new(), covers: vec![], tracks, playlist: None, album: None, artist: None };
        {
            let mut store = net.store.lock().unwrap();
            store.slots.insert("collection".into(), slot(Data::Collection(collection)));
            store.slots.insert("likes".into(), slot(Data::List(list)));
        }
        let snapshot = |key: &str| net.get(key).unwrap().unwrap();
        let open = snapshot("likes");
        for (liked, first, count) in [(true, "99", 13), (true, "99", 13), (false, "1", 12), (false, "1", 12)] {
            net.like_saved(&track(99), liked);
            let (list, collection) = (snapshot("likes"), snapshot("collection"));
            let (Data::List(l), Data::Collection(c)) = (&*list, &*collection) else { panic!("favorites cache") };
            assert!(!Arc::ptr_eq(&list, &open));
            assert_eq!(l.tracks.len(), count);
            assert_eq!(c.likes_count, count as u64);
            assert_eq!(c.likes_preview.len(), 8);
            assert_eq!(c.likes_preview[0].id, first);
            assert!(c.likes_preview.iter().zip(&l.tracks).all(|(a, b)| a.id == b.id));
        }
        net.dislike_saved(&track(2));
        net.dislike_saved(&track(2));
        let (list, collection) = (snapshot("likes"), snapshot("collection"));
        let (Data::List(list), Data::Collection(c)) = (&*list, &*collection) else { unreachable!() };
        assert!(!list.tracks.iter().chain(&c.likes_preview).any(|t| t.id == "2"));
        assert_eq!(c.likes_count, 11);
        let Data::List(original) = &*open else { unreachable!() };
        assert_eq!(original.tracks[0].id, "1");

        // Коллекцию уже загрузили, а «Мне нравится» ещё не открывали.
        net.store.lock().unwrap().slots.remove("likes");
        net.like_saved(&track(77), true);
        let preview = snapshot("collection");
        let Data::Collection(c) = &*preview else { unreachable!() };
        assert_eq!((c.likes_count, c.likes_preview[0].id.as_str()), (12, "77"));
        assert!(net.peek("likes").is_none());
        net.store.lock().unwrap().slots.get_mut("collection").unwrap().loading = true;
        net.like_saved(&track(78), true);
        assert!(net.store.lock().unwrap().slots["collection"].refresh_again);
    }
}

#[test]
fn renewing_credentials_keeps_the_session_but_not_stale_auth_errors() {
    let original = Net::new(Api::new("old"), "A".into(), Arc::new(|| {}));
    original.store.lock().unwrap().auth_failed = true;
    let active = original.renewed(Api::new("new"));
    assert!(active.same_session(&original));
    assert_eq!(active.api.token(), "new");
    assert!(!active.take_auth_failed());
    let login = |uid: &str| Net::new(Api::new("new"), uid.into(), Arc::new(|| {}));
    assert!(!active.same_session(&login("A")));
    assert!(!active.same_session(&login("B")));
}

#[test]
fn late_reaction_after_refresh_updates_live_cache() {
    let old = Net::new(Api::new("one"), "A".into(), Arc::new(|| {}));
    let net = old.renewed(Api::new("two"));
    let track = crate::api::parse_track(&serde_json::json!({"id":1, "title":"track"})).unwrap();
    let list = ListData { kind: ListKind::Likes, title: String::new(), covers: vec![], tracks: vec![track.clone()], playlist: None, album: None, artist: None };
    let mut store = net.store.lock().unwrap();
    store.slots.insert("likes".into(), Slot { data: Some(Ok(Arc::new(Data::List(list)))), loading: false, refresh_again: false, at: Instant::now() });
    drop(store);
    old.like_saved(&track, false);
    let list = net.get("likes").unwrap().unwrap();
    assert!(matches!(list.as_ref(), Data::List(v) if v.tracks.is_empty()));
}
