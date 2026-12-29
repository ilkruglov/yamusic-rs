//! Действия с карточки плейлиста, альбома, подкаста или книги без перехода на страницу.

use std::rc::Rc;

use slint::{ComponentHandle, SharedString};
use yamusic_core::api::target;
use yamusic_core::data::net_store::Net;
use super::state::{ArtistMark, CollectionState, EntityLike, merge_entity_likes};

use super::{pages, with_ctx, App, CTX, Ctx, MenuIcon, Page, PlaylistCardAction, PlaylistCardState};

fn playlist_parts(target: &str) -> Option<(&str, &str)> {
    let (owner, kind) = target.strip_prefix("playlist:")?.split_once(':')?;
    (owner.parse::<u64>().is_ok() && kind.parse::<i64>().is_ok()).then_some((owner, kind))
}

/// Немузыкальный альбом (`isNonMusic` оригинала, модуль 8413).
pub(super) fn is_nonmusic(kind: &str) -> bool {
    matches!(kind, "podcast" | "audiobook" | "fairy-tale")
}

/// Альбом, подкаст, книга или сказка с карточки: `album:ID:тип`. Тип нужен подписи и тосту подписки.
fn album_parts(target: &str) -> Option<(&str, &str)> {
    let (id, kind) = target.strip_prefix("album:")?.split_once(':')?;
    id.parse::<u64>().is_ok().then_some((id, kind))
}

pub(super) fn card_target(target: &str, kind: &str) -> SharedString {
    if playlist_parts(target).is_some() || target.starts_with("artist:") {
        return target.into();
    }
    let album = format!("{target}:{kind}");
    if album_parts(&album).is_some() { album.into() } else { SharedString::new() }
}

/// «Нравится» в меню. У подкаста и книги вместо лайка подписка, как ContextMenu подписки
/// оригинала (модули 44988 и 108).
pub(super) fn like_label(album_kind: Option<&str>, liked: bool) -> &'static str {
    match (album_kind, liked) {
        (Some("podcast"), false) => "Подписаться на подкаст",
        (Some("podcast"), true) => "Вы подписаны",
        (Some("audiobook"), false) => "Добавить на полку",
        (Some("audiobook"), true) => "Убрать с полки",
        (Some("fairy-tale"), false) => "Нравится",
        (Some("fairy-tale"), true) => "Не нравится",
        (_, false) => "Нравится",
        (_, true) => "Удалить из коллекции",
    }
}

impl Ctx {
    pub(super) fn update_playlist_cards(&self) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_playlist_card_revision(app.get_playlist_card_revision().wrapping_add(1));
    }

    fn playlist_card_state(&self, target: &str) -> PlaylistCardState {
        let st = self.st.borrow();
        // Трейлера у подкаста и книги нет: в меню альбома оригинала он только у музыки
        // (модуль 95756), на карточке — при `trailer.available`, а у них он false.
        if let Some((id, _)) = album_parts(target) {
            return PlaylistCardState {
                pinned: st.collection.pins.iter().any(|p| p.target.strip_prefix("album:") == Some(id)),
                liked: st.collection.liked_albums.contains(id),
                can_like: !st.uid.is_empty(),
                trailer: false,
            };
        }
        PlaylistCardState {
            pinned: st.collection.pins.iter().any(|p| p.target == target),
            liked: st.collection.liked_playlists.contains(target),
            can_like: !st.uid.is_empty() && playlist_parts(target).is_some_and(|(owner, _)| owner != st.uid),
            trailer: true,
        }
    }

    fn playlist_card_action(self: &Rc<Self>, action: PlaylistCardAction, target: &str, title: &str, x: f32, y: f32) {
        if let Some((id, kind)) = album_parts(target) {
            let album = target::album(id);
            match action {
                PlaylistCardAction::Play => self.play_target(&album, title, None),
                PlaylistCardAction::Pin => self.toggle_pin(album),
                PlaylistCardAction::Like => {
                    if self.playlist_card_state(target).can_like {
                        let cover = self.st.borrow().browse.cards.values().flatten().find(|c| c.target == album).and_then(|c| c.covers.first().cloned());
                        let cover = cover.or_else(|| pages::landing::card_cover(&album));
                        self.toggle_album_like(id, kind, title, cover.as_deref());
                    }
                }
                PlaylistCardAction::Trailer => {}
                PlaylistCardAction::Menu => self.open_playlist_card_menu(target, title, x, y),
            }
            return;
        }
        if target.starts_with("artist:") && action == PlaylistCardAction::Play {
            return self.open_landing_target(target, title, true);
        }
        let Some((owner, kind)) = playlist_parts(target) else { return };
        match action {
            PlaylistCardAction::Play => self.play_target(target, title, None),
            PlaylistCardAction::Pin => self.toggle_pin(target.to_string()),
            PlaylistCardAction::Like => {
                if self.playlist_card_state(target).can_like {
                    self.toggle_playlist_like(target, title);
                }
            }
            PlaylistCardAction::Trailer => self.play_trailer(format!("users/{owner}/playlists/{kind}")),
            PlaylistCardAction::Menu => self.open_playlist_card_menu(target, title, x, y),
        }
    }

    fn open_playlist_card_menu(&self, target: &str, title: &str, x: f32, y: f32) {
        let state = self.playlist_card_state(target);
        let mut entries = vec![self.menu_entry(
            "playlist-card-pin",
            if state.pinned { "Открепить" } else { "Закрепить" },
            if state.pinned { MenuIcon::Unpin } else { MenuIcon::Pin },
            false,
        )];
        if state.can_like {
            entries.push(self.menu_entry(
                "playlist-card-like",
                like_label(album_parts(target).map(|(_, kind)| kind), state.liked),
                if state.liked { MenuIcon::Liked } else { MenuIcon::Like },
                false,
            ));
        }
        if state.trailer {
            entries.push(self.menu_entry("playlist-card-trailer", "Трейлер", MenuIcon::Trailer, false));
        }
        self.st.borrow_mut().collection.playlist_card_menu = Some((target.to_string(), title.to_string()));
        self.show_menu(entries, x, y, true);
    }

    pub(super) fn playlist_card_menu_action(self: &Rc<Self>, action: &str) {
        let action = match action {
            "pin" => PlaylistCardAction::Pin,
            "like" => PlaylistCardAction::Like,
            "trailer" => PlaylistCardAction::Trailer,
            _ => return,
        };
        let selected = self.st.borrow_mut().collection.playlist_card_menu.take();
        if let Some((target, title)) = selected {
            self.playlist_card_action(action, &target, &title, 0.0, 0.0);
        }
    }

    fn set_playlist_liked(&self, target: &str, liked: bool) {
        {
            let mut st = self.st.borrow_mut();
            if liked {
                st.collection.liked_playlists.insert(target.to_string());
            } else {
                st.collection.liked_playlists.remove(target);
            }
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_page() == Page::List && self.list_target().as_deref() == Some(target) {
            app.set_list_liked(liked);
        }
        if app.get_page() == Page::Chart && self.chart_target().as_deref() == Some(target) {
            app.set_chart_liked(liked);
        }
        self.update_playlist_cards();
    }

    pub(super) fn toggle_playlist_like(self: &Rc<Self>, target: &str, title: &str) {
        let Some((owner, kind)) = playlist_parts(target) else { return };
        self.toggle_entity_like("playlists", format!("{owner}:{kind}"), title.to_owned(), None);
    }

    fn set_album_liked(&self, id: &str, liked: bool) {
        {
            let mut st = self.st.borrow_mut();
            if liked {
                st.collection.liked_albums.insert(id.to_string());
            } else {
                st.collection.liked_albums.remove(id);
            }
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_page() == Page::List && self.list_target().is_some_and(|t| t.strip_prefix("album:") == Some(id)) {
            app.set_list_liked(liked);
        }
        self.update_playlist_cards();
    }

    /// Лайк альбома, он же подписка на подкаст, книгу или сказку: у неё тост с обложкой и ссылками
    /// (`notifications-info.*-collection`, модуль 96295), ошибка —
    /// `error-messages.error-during-action` (модуль 92966).
    pub(super) fn toggle_album_like(self: &Rc<Self>, id: &str, kind: &str, title: &str, cover: Option<&str>) {
        let subscription = is_nonmusic(kind).then(|| (kind.to_owned(), cover.map(String::from)));
        self.toggle_entity_like("albums", id.to_owned(), title.to_owned(), subscription);
    }

    pub(super) fn same_session(&self, net: &Net) -> bool {
        self.st.borrow().net.as_ref().is_some_and(|active| active.same_session(net))
    }

    fn toggle_entity_like(self: &Rc<Self>, kind: &'static str, id: String, title: String, subscription: Option<(String, Option<String>)>) {
        let Some(net) = self.st.borrow().net.clone() else { return };
        let key = if kind == "playlists" { format!("playlist:{id}") } else { id.clone() };
        let (desired, start) = {
            let mut st = self.st.borrow_mut();
            let had = match kind {
                "albums" => st.collection.liked_albums.contains(&key),
                _ => st.collection.liked_playlists.contains(&key),
            };
            let entry = st.collection.entity_likes.entry((kind, id.clone()));
            let start = matches!(entry, std::collections::hash_map::Entry::Vacant(_));
            let pending = entry.or_insert(EntityLike { confirmed: had, desired: had });
            pending.desired = !pending.desired;
            (pending.desired, start)
        };
        self.show_entity_like(kind, &key, desired);
        if start {
            Self::save_entity_like(net, kind, id, key, title, desired, subscription);
        }
    }

    pub(super) fn merge_entity_snapshot(&self, kind: &'static str, ids: Vec<String>) {
        let mut st = self.st.borrow_mut();
        let mut fresh: std::collections::HashSet<String> = ids.into_iter().collect();
        let CollectionState { saved_entities, entity_likes, .. } = &mut st.collection;
        merge_entity_likes(kind, &mut fresh, saved_entities, entity_likes);
        let selected = match kind {
            "albums" => st.list.key.as_deref().and_then(|k| k.strip_prefix("album:")),
            _ => st.list.key.as_deref().filter(|k| k.starts_with("playlist:")),
        }.map(|key| fresh.contains(key));
        match kind {
            "albums" => st.collection.liked_albums = fresh,
            _ => st.collection.liked_playlists = fresh,
        }
        drop(st);
        if let Some(liked) = selected {
            let ui = self.ui();
            let app = ui.global::<App>();
            app.set_list_liked(liked);
        }
    }

    fn show_entity_like(&self, kind: &str, key: &str, liked: bool) {
        if kind == "albums" { self.set_album_liked(key, liked); }
        else { self.set_playlist_liked(key, liked); }
    }

    fn save_entity_like(net: Net, kind: &'static str, id: String, key: String, title: String, sent: bool, subscription: Option<(String, Option<String>)>) {
        std::thread::spawn(move || {
            let result = net.api.like_entity(&net.uid, kind, &id, !sent);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                let mut st = c.st.borrow_mut();
                let Some(net) = st.net.clone().filter(|active| active.same_session(&net)) else { return };
                if result.is_ok() { net.refresh("collection"); }
                let request = (kind, id.clone());
                if result.is_ok() { st.collection.saved_entities.insert((kind, key.clone()), sent); }
                let Some(pending) = st.collection.entity_likes.get_mut(&request) else { return };
                let next = pending.complete(sent, result.is_ok());
                let desired = pending.desired;
                if next.is_none() { st.collection.entity_likes.remove(&request); }
                drop(st);
                c.show_entity_like(kind, &key, desired);
                if let Some(next) = next {
                    Self::save_entity_like(net, kind, id, key, title, next, subscription);
                } else if let (Ok(()), Some((kind_word, cover))) = (&result, subscription) {
                    c.subscribe_toast(&kind_word, &title, &id, cover.as_deref(), desired);
                } else {
                    net.say(match result {
                        Ok(()) if desired => format!("«{title}» в коллекции"),
                        Ok(()) => format!("«{title}» удалён из коллекции"),
                        Err(e) => format!("Не удалось сохранить: {e}"),
                    });
                }
            }));
        });
    }

    pub(super) fn show_artist_mark(&self) {
        if let Some((id, _)) = self.current_artist() {
            self.ui().global::<App>().set_ar_liked(self.st.borrow().artist_mark(&id) == ArtistMark::Like);
        }
    }

    pub(super) fn toggle_artist_mark(&self, id: String, name: String, button: ArtistMark) {
        let Some(net) = self.st.borrow().net.clone() else { return };
        let mut st = self.st.borrow_mut();
        let old = st.artist_mark(&id);
        let desired = if old == button { ArtistMark::Neutral } else { button };
        let entry = st.artist.pending_artist_marks.entry(id.clone());
        let start = matches!(entry, std::collections::hash_map::Entry::Vacant(_));
        entry.or_insert(EntityLike { confirmed: old, desired }).desired = desired;
        drop(st);
        self.show_artist_mark();
        if start { Self::save_artist_mark(net, id, name, old, desired); }
    }

    fn save_artist_mark(net: Net, id: String, name: String, previous: ArtistMark, sent: ArtistMark) {
        std::thread::spawn(move || {
            let (dislike, remove) = sent.request(previous);
            let result = if dislike { net.api.dislike_artist(&net.uid, &id, remove) }
                else { net.api.like_entity(&net.uid, "artists", &id, remove) };
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                let mut st = c.st.borrow_mut();
                let Some(net) = st.net.clone().filter(|active| active.same_session(&net)) else { return };
                if result.is_ok() { st.artist.saved_artist_marks.insert(id.clone(), sent); }
                let saved = st.artist.saved_artist_marks.get(&id).copied().unwrap_or_else(|| st.remote_artist_mark(&id));
                let Some(pending) = st.artist.pending_artist_marks.get_mut(&id) else { return };
                pending.confirmed = saved;
                let next = pending.complete(sent, result.is_ok());
                if next.is_none() { st.artist.pending_artist_marks.remove(&id); }
                drop(st);
                c.show_artist_mark();
                if let Some(next) = next {
                    Self::save_artist_mark(net, id, name, saved, next);
                } else {
                    net.say(match result {
                        Err(e) => format!("Не удалось сохранить: {e}"),
                        Ok(()) => match (sent, dislike) {
                            (ArtistMark::Like, _) => format!("«{name}» в коллекции"),
                            (ArtistMark::Dislike, _) => format!("{name}: не нравится"),
                            (ArtistMark::Neutral, true) => format!("{name} убран из «Не нравится»"),
                            (ArtistMark::Neutral, false) => format!("«{name}» удалён из коллекции"),
                        },
                    });
                }
            }));
        });
    }


}

pub(super) fn register(app: &App) {
    app.on_playlist_card_state(|target, _| {
        CTX.with(|ctx| ctx.borrow().as_ref().map(|c| c.playlist_card_state(&target)).unwrap_or_default())
    });
    app.on_playlist_card_action(|action, target, title, x, y| {
        with_ctx(|c| c.playlist_card_action(action, &target, &title, x, y));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_target_for_playlists_albums_and_artists() {
        assert_eq!(card_target("playlist:42:1003", ""), "playlist:42:1003");
        assert_eq!(card_target("album:18837614", "podcast"), "album:18837614:podcast");
        assert_eq!(album_parts("album:18837614:audiobook"), Some(("18837614", "audiobook")));
        assert_eq!(card_target("album:123", ""), "album:123:");
        assert_eq!(album_parts("album:123:"), Some(("123", "")));
        assert_eq!(card_target("album:123", "single"), "album:123:single");
        assert_eq!(card_target("artist:5", ""), "artist:5");
        assert_eq!(card_target("tag:rock", ""), "");
    }
}
