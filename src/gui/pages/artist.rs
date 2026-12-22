//! Страница исполнителя.

use std::rc::Rc;
use std::sync::Arc;

use slint::{Color, ComponentHandle};
use yamusic_core::api::target;
use yamusic_core::data::net_store::Data;
use yamusic_core::fmt::{plural_word as plural, tracks_word};
use yamusic_core::player::{Cmd, ListKind, Source};

use crate::gui::{with_ctx, App, Ctx, Page};

/// Картинка блока «Знакомое вам» на странице исполнителя — адрес из FamiliarYou оригинала.
const FAMILIAR_COVER: &str = "avatars.mds.yandex.net/get-music-misc/2419084/img.65faec7dd0866004f49a38bc/%%";

impl Ctx {
    pub(in crate::gui) fn refresh_artist(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let (net, key) = {
            let st = self.st.borrow();
            (st.net.clone(), st.artist.key.clone())
        };
        let (Some(net), Some(key)) = (net, key) else { return };
        match net.get(&key) {
            None => app.set_ar_loading(true),
            Some(Err(e)) => {
                app.set_ar_loading(false);
                self.toast(format!("Не удалось загрузить исполнителя: {e}"));
            }
            Some(Ok(data)) => {
                app.set_ar_loading(false);
                if self.st.borrow().artist.shown.as_ref().is_some_and(|d| Arc::ptr_eq(d, &data)) {
                    return;
                }
                self.st.borrow_mut().artist.shown = Some(data.clone());
                let Data::Artist(a) = &*data else { return };
                app.set_ar_name(a.name.clone().into());
                app.set_ar_listeners(a.listeners.map(yamusic_core::fmt::listeners_word).unwrap_or_default().into());
                app.set_ar_tint(a.color.map(|c| Color::from_argb_u8(178, c[0], c[1], c[2])).unwrap_or(Color::from_argb_u8(0, 0, 0, 0)));
                app.set_ar_liked(self.st.borrow().artist_mark(&a.id) == crate::gui::state::ArtistMark::Like);
                self.load_disliked_artists();
                app.set_ar_pinned(self.st.borrow().collection.pins.iter().any(|p| p.target == key));
                app.set_ar_popular(self.track_model(&a.popular));
                let fam = if a.familiar_tracks > 0 {
                    let mut s = tracks_word(a.familiar_tracks);
                    if a.familiar_albums > 0 {
                        s.push_str(&format!(" • {} {}", a.familiar_albums, plural(a.familiar_albums, "альбом", "альбома", "альбомов")));
                    }
                    s
                } else {
                    String::new()
                };
                if !fam.is_empty() && app.get_ar_familiar_cover().size().width == 0 {
                    let size = self.size_for(58.0);
                    let weak = self.ui.clone();
                    self.images.get(&yamusic_core::api::pic(FAMILIAR_COVER, size), size, move |img| {
                        if let Some(ui) = weak.upgrade() {
                            ui.global::<App>().set_ar_familiar_cover(img.clone());
                        }
                    });
                }
                app.set_ar_familiar(fam.into());
                app.set_ar_release(self.card_model("ar-release", a.release.as_slice(), 204.0));
                app.set_ar_studio(self.card_model("ar-studio", &a.studio, 191.0));
                app.set_ar_albums(self.card_model("ar-albums", &a.albums, 191.0));
                app.set_ar_playlists(self.card_model("ar-playlists", &a.playlists, 191.0));
                app.set_ar_compilations(self.card_model("ar-compilations", &a.compilations, 191.0));
                app.set_ar_similar(self.card_model("ar-similar", &a.similar, 191.0));
                if let Some(uri) = &a.cover {
                    let size = self.size_for(204.0);
                    let w = self.ui.clone();
                    let k = key.clone();
                    self.images.get(&yamusic_core::api::pic(uri, size), size, move |img| {
                        with_ctx(|c| {
                            if c.st.borrow().artist.key.as_deref() == Some(k.as_str()) {
                                if let Some(ui) = w.upgrade() {
                                    ui.global::<App>().set_ar_cover(img.clone());
                                }
                            }
                        })
                    });
                }
                self.st.borrow_mut().artist.tracks = a.popular.clone();
                self.update_artist_current();
            }
        }
    }

    pub(in crate::gui) fn current_artist(&self) -> Option<(String, String)> {
        let data = self.st.borrow().artist.shown.clone()?;
        let Data::Artist(a) = &*data else { return None };
        Some((a.id.clone(), a.name.clone()))
    }

    pub(in crate::gui) fn update_artist_current(&self) {
        let s = self.player.state();
        let cur = s.track.as_ref().and_then(|t| self.st.borrow().artist.tracks.iter().position(|x| x.id == t.id));
        self.ui().global::<App>().set_ar_current(cur.map(|i| i as i32).unwrap_or(-1));
        self.update_source(&s.source);
    }

    fn load_disliked_artists(self: &Rc<Self>) {
        if self.st.borrow().artist.disliked.is_some() {
            return;
        }
        let Some(net) = self.st.borrow().net.clone() else { return };
        let uid = self.st.borrow().uid.clone();
        std::thread::spawn(move || {
            let Ok(list) = net.api.disliked_artists(&uid) else { return };
            let ids = list.into_iter().map(|a| a.id).collect();
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| { if c.same_session(&net) { c.st.borrow_mut().artist.disliked = Some(ids); } }));
        });
    }

    pub(in crate::gui) fn toggle_artist_dislike(self: &Rc<Self>, id: String, name: String) {
        self.toggle_artist_mark(id, name, crate::gui::state::ArtistMark::Dislike);
    }
}

/// Привязать колбэки страницы исполнителя.
pub(super) fn bind(app: &App) {
    app.on_artist_play(|| {
        with_ctx(|c| {
            let Some((id, name)) = c.current_artist() else { return };
            if c.ui().global::<App>().get_ar_source() {
                return c.player.send(Cmd::PlayPause);
            }
            if let Some(net) = c.st.borrow().net.clone() {
                net.play_artist(&c.player, &id, &name, None);
            }
            c.st.borrow_mut().started = true;
        })
    });
    app.on_artist_play_track(|i| {
        with_ctx(|c| {
            let Some((id, name)) = c.current_artist() else { return };
            let Ok(i) = usize::try_from(i) else { return };
            let Some(track_id) = c.st.borrow().artist.tracks.get(i).map(|track| track.id.clone()) else { return };
            let state = c.player.state();
            if matches!(&state.source, Source::List { kind: ListKind::Artist, id: current, .. } if current == &id)
                && state.track.as_ref().is_some_and(|track| track.id == track_id) {
                return c.player.send(Cmd::PlayPause);
            }
            if let Some(net) = c.st.borrow().net.clone() {
                net.play_artist(&c.player, &id, &name, Some(track_id));
            }
            c.st.borrow_mut().started = true;
        })
    });
    app.on_artist_like_track(|i| {
        with_ctx(|c| {
            let Some(t) = c.st.borrow().artist.tracks.get(i.max(0) as usize).cloned() else { return };
            c.like(t);
        })
    });
    app.on_artist_like(|| {
        with_ctx(|c| {
            let Some((id, name)) = c.current_artist() else { return };
            c.toggle_artist_mark(id, name, crate::gui::state::ArtistMark::Like);
        })
    });
    app.on_artist_pin(|| {
        with_ctx(|c| {
            if let Some((id, _)) = c.current_artist() {
                c.toggle_pin(target::artist(&id));
            }
        })
    });
    app.on_artist_familiar(|| {
        with_ctx(|c| {
            if let Some((id, _)) = c.current_artist() {
                c.navigate(Page::List, Some(format!("familiar:{id}")), true);
            }
        })
    });
    app.on_artist_trailer(|| {
        with_ctx(|c| {
            if let Some((id, _)) = c.current_artist() {
                c.play_trailer(format!("artists/{id}"));
            }
        })
    });
}
