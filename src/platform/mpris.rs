//! MPRIS на Linux: медиаклавиши, плеер в панели GNOME и KDE, playerctl. Сервер D-Bus живёт
//! в своём потоке на однопоточном исполнителе: `mpris_server::Player` не Send. Состояние,
//! как и у статуса Discord, он берёт у плеера сам, а команды отдаёт в поток интерфейса.

use yamusic_core::api::Track;
use yamusic_core::config::log;
use yamusic_core::player::{Player, Repeat, Shared};
use async_io::Timer;
use mpris_server::{LoopStatus, Metadata, PlaybackStatus, Player as Server, Time, TrackId};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

/// Команда от системы. Время — в секундах.
pub enum Event {
    PlayPause,
    Play,
    Pause,
    Next,
    Prev,
    SeekTrack(TrackId, i64),
    SeekBy(f32),
    Volume(f32),
    /// Повтор: выключен, весь список, один трек.
    Repeat(Repeat),
    /// Перемешивание очереди.
    Shuffle(bool),
    Raise,
    Quit,
}

/// Поднять сервер. Без сессионной шины D-Bus (WSL, голый оконный менеджер) приложение
/// просто работает без MPRIS, причина остаётся в логе.
pub fn spawn(player: Player, on_event: impl Fn(Event) + Send + 'static) {
    let started = std::thread::Builder::new().name("mpris".into()).spawn(move || {
        if let Err(e) = async_io::block_on(run(player, on_event)) {
            log(format!("MPRIS: {e}"));
        }
    });
    if let Err(e) = started {
        log(format!("MPRIS: поток не запустился: {e}"));
    }
}

async fn run(player: Player, on_event: impl Fn(Event) + 'static) -> mpris_server::zbus::Result<()> {
    let server = Server::builder("yamusic_rs")
        .identity(env!("APP_NAME"))
        .desktop_entry("yamusic-rs")
        .can_raise(true)
        .can_quit(true)
        .can_play(true)
        .can_pause(true)
        .can_seek(true)
        .build()
        .await?;

    let on_event = Rc::new(on_event);
    let send = |e: fn() -> Event| {
        let f = on_event.clone();
        move |_: &Server| f(e())
    };
    server.connect_play_pause(send(|| Event::PlayPause));
    server.connect_play(send(|| Event::Play));
    server.connect_pause(send(|| Event::Pause));
    server.connect_stop(send(|| Event::Pause));
    server.connect_next(send(|| Event::Next));
    server.connect_previous(send(|| Event::Prev));
    server.connect_raise(send(|| Event::Raise));
    server.connect_quit(send(|| Event::Quit));
    let f = on_event.clone();
    server.connect_seek(move |_, offset| f(Event::SeekBy(secs(offset))));
    let f = on_event.clone();
    server.connect_set_position(move |_, id, pos| f(Event::SeekTrack(id.clone(), pos.as_micros())));
    let f = on_event.clone();
    server.connect_set_volume(move |_, v| f(Event::Volume(v.clamp(0.0, 1.0) as f32)));
    let f = on_event.clone();
    server.connect_set_loop_status(move |_, status| f(Event::Repeat(repeat_of(status))));
    let f = on_event.clone();
    server.connect_set_shuffle(move |_, on| f(Event::Shuffle(on)));

    futures_lite::future::or(server.run(), follow(&server, &player)).await;
    Ok(())
}

/// Раз в полсекунды переносит состояние плеера в свойства MPRIS. Сигналы об изменениях
/// сервер шлёт сам, но только когда значение действительно поменялось.
async fn follow(server: &Server, player: &Player) {
    let mut track: Option<String> = None;
    // Обложка текущего трека: (id трека, канал из потока загрузки). Качаем в фоне,
    // чтобы сеть не задерживала метаданные и обработку D-Bus.
    let mut art: Option<(String, mpsc::Receiver<Option<PathBuf>>)> = None;
    // Где была позиция при прошлой проверке: скачок больше пары секунд — это перемотка,
    // о ней клиентам нужно сообщить сигналом Seeked.
    let mut last: Option<(Instant, f32)> = None;
    loop {
        Timer::after(Duration::from_millis(500)).await;
        let s = player.state();
        let id = s.track.as_ref().map(|t| t.id.clone());
        if id != track {
            // Сначала метаданные без обложки: контроллер не ждёт сеть.
            let metadata = s.track.as_ref().map_or_else(Metadata::new, |t| metadata(t, s.duration, None));
            let has = s.track.is_some();
            let _ = server.set_metadata(metadata).await;
            let _ = server.set_can_go_next(has).await;
            let _ = server.set_can_go_previous(has).await;
            art = match s.track.as_ref() {
                Some(t) if t.cover_url(400).is_some() => {
                    let art_id = t.id.clone();
                    let t = t.clone();
                    let (tx, rx) = mpsc::channel();
                    std::thread::spawn(move || {
                        let _ = tx.send(cover_file(&t));
                    });
                    Some((art_id, rx))
                }
                _ => None,
            };
            track = id;
            last = None;
        }
        // Обложка скачалась — публикуем метаданные ещё раз, если трек не сменился.
        if let Some((id, rx)) = art.take() {
            match rx.try_recv() {
                Ok(found) => {
                    if s.track.as_ref().is_some_and(|t| t.id == id) {
                        if let Some(t) = s.track.as_ref() {
                            let _ = server.set_metadata(metadata(t, s.duration, found.as_deref())).await;
                        }
                    }
                }
                Err(TryRecvError::Empty) => art = Some((id, rx)),
                Err(TryRecvError::Disconnected) => {}
            }
        }
        let _ = server.set_playback_status(status(&s)).await;
        let _ = server.set_volume(f64::from(s.volume)).await;
        // Свойства меняются только когда поменялось значение — сервер сам сравнивает.
        let _ = server.set_loop_status(loop_status(s.repeat)).await;
        let _ = server.set_shuffle(s.shuffle).await;
        server.set_position(time(s.position));
        let expected = last.map(|(at, pos)| if s.playing { pos + at.elapsed().as_secs_f32() } else { pos });
        if expected.is_some_and(|e| (e - s.position).abs() > 2.0) {
            let _ = server.seeked(time(s.position)).await;
        }
        last = Some((Instant::now(), s.position));
    }
}

fn status(s: &Shared) -> PlaybackStatus {
    match (&s.track, s.playing) {
        (None, _) => PlaybackStatus::Stopped,
        (Some(_), true) => PlaybackStatus::Playing,
        (Some(_), false) => PlaybackStatus::Paused,
    }
}

fn metadata(t: &Track, duration: f32, art: Option<&Path>) -> Metadata {
    let title = if t.version.is_empty() { t.title.clone() } else { format!("{} ({})", t.title, t.version) };
    let mut b = Metadata::builder().trackid(track_id(&t.id)).title(title).artist([t.artists.clone()]);
    if !t.album_title.is_empty() {
        b = b.album(t.album_title.clone());
    }
    if duration > 0.0 {
        b = b.length(time(duration));
    } else if t.duration_ms > 0 {
        b = b.length(Time::from_millis(t.duration_ms as i64));
    }
    if let Some(uri) = art.and_then(art_uri) {
        b = b.art_url(uri);
    }
    b.build()
}

/// Путь объекта D-Bus для трека: в нём допустимы только буквы, цифры и `_`.
fn track_id(id: &str) -> TrackId {
    TrackId::try_from(yamusic_core::player::track_path(id)).unwrap_or(TrackId::NO_TRACK)
}

/// Повтор плеера → свойство MPRIS.
fn loop_status(repeat: Repeat) -> LoopStatus {
    match repeat {
        Repeat::Off => LoopStatus::None,
        Repeat::All => LoopStatus::Playlist,
        Repeat::One => LoopStatus::Track,
    }
}

/// Свойство MPRIS → повтор плеера.
fn repeat_of(status: LoopStatus) -> Repeat {
    match status {
        LoopStatus::None => Repeat::Off,
        LoopStatus::Playlist => Repeat::All,
        LoopStatus::Track => Repeat::One,
    }
}

/// Обложка для контроллеров: GNOME показывает `mpris:artUrl` только из `file://`,
/// https-ссылку он не скачивает. Кладём картинку в кэш приложения, перезаписывая файл.
fn cover_file(t: &Track) -> Option<PathBuf> {
    let url = t.cover_url(400)?;
    let bytes = reqwest::blocking::Client::new()
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .ok()?
        .error_for_status()
        .ok()?
        .bytes()
        .ok()?;
    let dir = yamusic_core::config::cache_dir();
    std::fs::create_dir_all(&dir).ok()?;
    // Имя с id трека: контроллеры кэшируют картинку по адресу, и при том же имени
    // новая обложка могла не обновиться. Старые файлы убираем, чтобы кэш не рос.
    let safe: String = t.id.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("mpris-cover") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let path = dir.join(format!("mpris-cover-{safe}"));
    std::fs::write(&path, &bytes).ok()?;
    Some(path)
}

/// `file://`-адрес для MPRIS: контроллеры ждут корректный URI (с экранированием), а не путь.
fn art_uri(path: &Path) -> Option<String> {
    reqwest::Url::from_file_path(path).ok().map(|u| u.to_string())
}

fn time(secs: f32) -> Time {
    Time::from_micros((secs.max(0.0) * 1_000_000.0) as i64)
}

fn secs(t: Time) -> f32 {
    t.as_micros() as f32 / 1_000_000.0
}

#[cfg(test)]
mod tests {
    #[test]
    fn loop_status_round_trip() {
        use yamusic_core::player::Repeat;
        use mpris_server::LoopStatus;
        for r in [Repeat::Off, Repeat::All, Repeat::One] {
            assert_eq!(super::repeat_of(super::loop_status(r)), r);
        }
        for st in [LoopStatus::None, LoopStatus::Playlist, LoopStatus::Track] {
            assert_eq!(super::loop_status(super::repeat_of(st)), st);
        }
    }

    #[test]
    fn art_uri_is_file_scheme() {
        let uri = super::art_uri(std::path::Path::new("/tmp/cover art.png")).expect("uri");
        assert!(uri.starts_with("file:///"), "{uri}");
        assert!(!uri.contains(' '), "{uri}");
    }

    #[test]
    fn track_id() {
        let ok = |id: &str| super::track_id(id) != mpris_server::TrackId::NO_TRACK;
        assert!(ok("12345"));
        assert!(ok("12345:678"));
        assert!(ok(""));
    }
}
#[cfg(test)]
#[test]
#[ignore = "requires dbus-run-session and gdbus"]
fn transport_delivers_position_in_command_order() {
    use std::{process::Command, sync::{mpsc, Arc}};
    const BUS: &str = "org.mpris.MediaPlayer2.yamusic_rs";
    const CHILD: &str = "YAMUSIC_MPRIS_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = Command::new("dbus-run-session")
            .arg("--").arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "platform::mpris::transport_delivers_position_in_command_order"])
            .env(CHILD, "1").status().unwrap();
        assert!(status.success());
        return;
    }

    let (tx, rx) = mpsc::channel();
    spawn(Player::spawn(Arc::new(|| {})), move |event| { let _ = tx.send(event); });
    assert!(Command::new("gdbus").args(["wait", "--session", "--timeout", "10", BUS]).status().unwrap().success());
    for (method, args) in [("Previous", vec![]), ("SetPosition", vec!["/song", "30000000"]), ("Seek", vec!["2000000"])] {
        let output = Command::new("gdbus")
            .args(["call", "--session", "--dest", BUS, "--object-path", "/org/mpris/MediaPlayer2", "--method"])
            .arg(format!("org.mpris.MediaPlayer2.Player.{method}")).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
    let next = || rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(next(), Event::Prev));
    assert!(matches!(next(), Event::SeekTrack(id, 30_000_000) if id.as_str() == "/song"));
    assert!(matches!(next(), Event::SeekBy(seconds) if seconds == 2.0));
}
