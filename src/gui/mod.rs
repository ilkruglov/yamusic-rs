//! Окно на Slint: связывает интерфейс с плеером и данными.

slint::include_modules!();

mod album_about;
mod classic;
mod covers;
mod download;
mod fullscreen;
mod keys;
mod menus;
mod modals;
mod nav;
mod pages;
mod player_ui;
mod playlist_cards;
mod scroll_memory;
mod shell;
mod state;
mod track_about;
mod track_card;
mod wheel;

use yamusic_core::api::{Card, Track};
use yamusic_core::config::{log, Config};
use yamusic_core::fmt::{group_digits, mm_ss};
use crate::platform::{sys, PlatformHandles};
use yamusic_core::player::{Cmd, Loudness, Player};
use covers::{CoverModel, Images};
use modals::music_dir;
use shell::{apply_mode, load_assets, load_id_icons, notifier, Places, reveal, save_places, start_updates};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};
use state::State;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::Ordering;

struct Ctx {
    ui: slint::Weak<AppWindow>,
    /// Лёгкий режим работы: без анимаций, кэши меньше.
    lite: Cell<bool>,
    player: Player,
    platform: PlatformHandles,
    images: Images,
    tracks: Rc<VecModel<TrackItem>>,
    list_window: Cell<(usize, usize)>,
    grid_window: Cell<(usize, usize)>,
    st: RefCell<State>,
}

thread_local! {
    static CTX: RefCell<Option<Rc<Ctx>>> = const { RefCell::new(None) };
}

fn with_ctx(f: impl FnOnce(&Rc<Ctx>)) {
    let c = CTX.with(|c| c.borrow().clone());
    if let Some(c) = c {
        f(&c);
    }
}

impl Ctx {
    fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("окно живо")
    }

    /// Ближайший размер обложки для `css` логических пикселей.
    fn size_for(&self, css: f32) -> u32 {
        // Ровно под экран: картинка 1:1 рисуется без сглаживания, а это вдвое быстрее.
        // Адрес на сервере округляет `api::pic`.
        ((css * self.ui().window().scale_factor()).round() as u32).clamp(1, 1000)
    }

    fn load_cover<T: Clone + 'static>(&self, model: &Rc<VecModel<T>>, i: usize, uri: Option<&str>, css: f32, set: fn(&mut T, Image)) {
        let Some(uri) = uri else { return };
        let size = self.size_for(css);
        let m = Rc::downgrade(model);
        self.images.get(&yamusic_core::api::pic(uri, size), size, move |img| {
            let Some(m) = m.upgrade() else { return };
            if let Some(mut row) = m.row_data(i) {
                set(&mut row, img.clone());
                m.set_row_data(i, row);
            }
        });
    }

    /// Обложка строки `CoverModel`: сторона `css` — в пикселях макета.
    fn cover<T>(&self, uri: Option<&str>, css: f32, set: fn(&mut T, Image)) -> Option<covers::Cover<T>> {
        let px = self.size_for(css);
        uri.filter(|u| !u.is_empty()).map(|u| covers::Cover { url: yamusic_core::api::pic(u, px), previous_url: None, px, set })
    }

    fn track_item(&self, t: &Track) -> TrackItem {
        TrackItem {
            id: t.id.as_str().into(),
            title: t.title.clone().into(),
            version: t.version.clone().into(),
            artists: t.artists.clone().into(),
            album: t.album_title.clone().into(),
            duration: if self.ui().global::<App>().get_classic() { classic::m_ss(t.duration_ms / 1000) } else { mm_ss(t.duration_ms) }.into(),
            cover: Image::default(),
            explicit: t.explicit,
            best: t.best,
            available: true,
            artist_names: ModelRc::from(Rc::new(VecModel::from(
                if t.artist_list.iter().all(|a| a.id.is_empty()) {
                    Vec::new()
                } else {
                    t.artist_list.iter().map(|a| SharedString::from(a.name.as_str())).collect::<Vec<_>>()
                },
            ))),
            shift: 0,
            num: 0,
            date: SharedString::new(),
            soon: false,
            dl_state: 0,
        }
    }

    fn card_model(self: &Rc<Self>, block: &str, cards: &[Card], css: f32) -> ModelRc<CardItem> {
        self.st.borrow_mut().browse.cards.insert(block.to_string(), cards.to_vec());
        self.visible_cards(cards, css)
    }

    fn visible_cards(&self, cards: &[Card], css: f32) -> ModelRc<CardItem> {
        let rows = cards
            .iter()
            .map(|c| {
                let item = CardItem {
                    title: c.title.clone().into(),
                    playlist_target: playlist_cards::card_target(&c.target, &c.kind),
                    subtitle: c.subtitle.clone().into(),
                    round: c.round,
                    year: c.year.clone().into(),
                    likes: c.likes.map(group_digits).unwrap_or_default().into(),
                    explicit: c.explicit,
                    line2: if c.lines[0].is_empty() { c.subtitle.clone() } else { c.lines[0].clone() }.into(),
                    line3: if c.lines[1].is_empty() { c.year.to_lowercase() } else { c.lines[1].clone() }.into(),
                    ..Default::default()
                };
                let uri = |i: usize| c.covers.get(i).map(|s| s.as_str());
                let pics = [
                    self.cover(uri(0), css, |r: &mut CardItem, img| r.cover = img),
                    self.cover(uri(1), css * 0.6, |r: &mut CardItem, img| r.cover2 = img),
                    self.cover(uri(2), css * 0.6, |r: &mut CardItem, img| r.cover3 = img),
                ];
                (item, pics.into_iter().flatten().collect())
            })
            .collect();
        ModelRc::from(CoverModel::new(&self.images, rows))
    }

    fn track_model(self: &Rc<Self>, tracks: &[Track]) -> ModelRc<TrackItem> {
        let model = Rc::new(VecModel::from(tracks.iter().map(|t| self.track_item(t)).collect::<Vec<_>>()));
        for (i, t) in tracks.iter().enumerate() {
            self.load_cover(&model, i, t.cover.as_deref(), 40.0, |r, img| r.cover = img);
        }
        ModelRc::from(model)
    }
}

pub fn run(start_hidden: bool) -> Result<(), slint::PlatformError> {
    // Настроек ещё нет — первый запуск: язык берём из языков системы, как оригинал. Дальше
    // он сохраняется вместе с остальными настройками и уже не меняется сам.
    let first_run = !yamusic_core::config::dir().join("config.json").exists();
    let mut cfg = Config::load();
    if first_run {
        let preferred = sys::preferred_languages();
        cfg.lang = crate::i18n::system_lang(&preferred, crate::i18n::available()).into();
        log(format!("язык интерфейса по языкам системы {preferred:?}: {}", cfg.lang));
    }
    yamusic_core::api::set_lang(&cfg.lang);
    crate::i18n::set_lang(&cfg.lang);
    let dark = match cfg.theme.as_str() {
        "dark" => true,
        "light" => false,
        _ => !sys::system_light_theme(),
    };
    let ui = AppWindow::new()?;
    ui.global::<Theme>().set_dark(dark || cfg.skin != "classic");
    let lite = cfg.mode == "lite";
    apply_mode(&ui, lite);
    load_assets(&ui);
    load_id_icons(&ui);
    yamusic_core::update::ENABLED.store(cfg.check_updates, Ordering::Relaxed);
    start_updates(&ui);

    yamusic_core::api::ALLOW_EXPLICIT.store(cfg.allow_explicit, Ordering::Relaxed);
    let player = Player::spawn_with_output(notifier(), cfg.asio_driver.clone(), cfg.asio_limit);
    player.send(Cmd::Volume(cfg.volume));
    if cfg.log_volume {
        player.send(Cmd::Loudness(Loudness::Decibels));
    }
    player.send(Cmd::Crossfade(cfg.crossfade()));
    if let Some(t) = cfg.token.clone() {
        player.send(Cmd::Login(t));
    }

    let tracks = Rc::new(VecModel::<TrackItem>::default());
    let app = ui.global::<App>();
    #[cfg(all(windows, feature = "asio"))]
    setup_audio_output(&app, cfg.asio_driver.as_deref());
    app.set_asio_limit(cfg.asio_limit);
    app.set_tracks(ModelRc::from(tracks.clone()));
    app.set_version(env!("CARGO_PKG_VERSION").into());
    app.set_donate_shown(cfg.donate_hidden != env!("CARGO_PKG_VERSION"));
    app.set_app_name(env!("APP_NAME").into());
    app.set_repository(env!("CARGO_PKG_REPOSITORY").into());
    app.set_theme_mode(cfg.theme.clone().into());
    app.set_lang(cfg.lang.clone().into());
    ui.global::<T>().set_lang(cfg.lang.clone().into());
    ui.global::<T>().on_tr(|s: SharedString| SharedString::from(crate::i18n::tr(s.as_str())));
    app.set_nav_collapsed(cfg.navbar_collapsed);
    app.set_hide_nav_trends(cfg.hide_nav_trends);
    app.set_hide_nav_concerts(cfg.hide_nav_concerts);
    app.set_hide_nav_nonmusic(cfg.hide_nav_nonmusic);
    app.set_classic(cfg.skin == "classic");
    app.set_system_frame(cfg.system_frame);
    yamusic_core::api::CLASSIC.store(cfg.skin == "classic", Ordering::Relaxed);

    let platform = PlatformHandles::spawn(&player, cfg.discord_enabled, cfg.discord_app_id.clone());
    app.set_discord_on(cfg.discord_enabled);
    app.set_autostart(sys::autostart_enabled());
    app.set_check_updates(cfg.check_updates);
    app.set_update_install_supported(cfg!(windows));
    app.set_update_notify_only(cfg.update_notify_only);
    app.set_allow_explicit(cfg.allow_explicit);
    app.set_linux(cfg!(target_os = "linux"));
    app.set_translations(crate::i18n::available());
    app.set_download_dir(music_dir(&cfg).display().to_string().into());
    app.set_download_flac(cfg.download_flac);
    keys::init(&app, &cfg.hotkeys);
    app.set_log_volume(cfg.log_volume);
    app.set_wave_motion(cfg.wave_motion);
    app.set_crossfade(cfg.crossfade_secs > 0);
    app.set_crossfade_secs(cfg.crossfade_len() as i32);
    app.set_hidden_blocks(pages::landing::hidden_titles(&cfg).into());
    let places = Rc::new(Places::default());
    places.mini.set(cfg.mini_pos.map(|[x, y]| slint::PhysicalPosition::new(x, y)));
    places.classic_mini.set(cfg.mini_size.map(|[w, h]| slint::PhysicalSize::new(w, h)));
    if let Some([w, h]) = cfg.window_size {
        let size = slint::PhysicalSize::new(w, h);
        places.restored.set(Some(size));
        ui.window().set_size(size);
    }
    if let Some([x, y]) = cfg.window_pos {
        ui.window().set_position(slint::PhysicalPosition::new(x, y));
    }
    if cfg.window_maximized {
        ui.window().set_maximized(true);
        app.set_maximized(true);
    }
    let ctx = Rc::new(Ctx {
        ui: ui.as_weak(),
        lite: Cell::new(lite),
        player: player.clone(),
        platform,
        images: Images::new(lite),
        tracks,
        list_window: Cell::new((0, 32)),
        grid_window: Cell::new((0, 32)),
        st: RefCell::new(State::new(cfg, dark)),
    });
    CTX.with(|c| *c.borrow_mut() = Some(ctx.clone()));
    if ctx.st.borrow().cfg.token.is_none() {
        ctx.login_start();
    } else {
        ctx.refresh_token_if_needed();
    }

    player_ui::bind(&app, &player);
    nav::bind(&app);
    fullscreen::bind(&app);
    menus::bind(&app);
    modals::bind(&app);
    pages::bind(&app);
    playlist_cards::register(&app);
    classic::register(&app);
    classic::dialogs::register(&ui);
    classic::radio::register(&app);
    scroll_memory::register(&app);
    track_about::register(&app);
    pages::landing::load_concert_assets(&app);

    let _timers = shell::bind_window(&ui, &places, &player);

    if !start_hidden || !crate::platform::tray_active() {
        reveal(&ui);
    }
    slint::run_event_loop_until_quit()?;
    player.leave();
    save_places(&ui, &places);
    sys::cleanup();
    // Фоновые потоки (аудио, сеть, обложки) не ждём: иначе процесс может остаться
    // без окна и держать мьютекс, и следующий запуск молча закроется.
    std::process::exit(0)
}

#[cfg(all(windows, feature = "asio"))]
fn setup_audio_output(app: &App<'_>, configured: Option<&str>) {
    let mut drivers = yamusic_core::audio::asio::names(configured);
    let mut names: Vec<SharedString> = std::iter::once(crate::i18n::tr("Системный выход").into())
        .chain(drivers.iter().map(|name| format!("ASIO · {name}").into()))
        .collect();
    let current = configured.map_or(0, |name| {
        let index = drivers.iter().position(|driver| driver == name).unwrap_or_else(|| {
            drivers.push(name.to_string());
            names.push(format!("ASIO · {name} (недоступен)").into());
            drivers.len() - 1
        });
        index as i32 + 1
    });
    app.set_asio_available(true);
    app.set_audio_outputs(ModelRc::new(VecModel::from(names)));
    app.set_audio_output_index(current);
    app.on_select_audio_output(move |index| {
        with_ctx(|ctx| {
            let ui = ctx.ui();
            let app = ui.global::<App>();
            let driver = match index {
                0 => None,
                i if i > 0 && (i as usize) <= drivers.len() => drivers.get(i as usize - 1).cloned(),
                _ => return,
            };
            if app.get_audio_output_pending() { return; }
            app.set_audio_output_pending(true);
            ctx.player.send(Cmd::Output(driver, Box::new(|active, error| {
                let _ = slint::invoke_from_event_loop(move || with_ctx(|ctx| {
                    let result = {
                        let mut state = ctx.st.borrow_mut();
                        if error.is_none() {
                            state.cfg.asio_driver = active.clone();
                            state.cfg.save_to_disk()
                        } else {
                            Ok(())
                        }
                    };
                    let ui = ctx.ui();
                    let app = ui.global::<App>();
                    app.set_audio_output_pending(false);
                    setup_audio_output(&app, active.as_deref());
                    if let Some(message) = error {
                        ctx.toast(message);
                    } else if let Err(e) = result {
                        ctx.toast(format!("Аудиовыход переключён, но выбор не сохранён: {e}"));
                    }
                }));
            })));
        });
    });
}
