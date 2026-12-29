use super::*;
use super::loading::load_track;
use crate::player::queue::ListPlay;
use crate::player::wave_session::Resume;
use crate::player::{After, Player};
use std::collections::VecDeque;
use std::io::Cursor;

#[test]
fn failed_download_does_not_finish_or_repeat_the_track() {
    for repeat in [Repeat::Off, Repeat::One] {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        engine.q.repeat = repeat;
        engine.q.current = crate::api::parse_track(&serde_json::json!({"id": 7, "title": "track"}));
        engine.current_buf = Some(Buf::failed_for_test());
        engine.loaded = true;
        engine.finish_track();
        assert_eq!(engine.errors_in_row, 1);
        assert!(engine.q.history.is_empty());
        assert!(engine.sh().error.as_ref().unwrap().0.contains("загрузка прервалась"));
    }
}

#[test]
fn excellent_quality_opens_flac_and_falls_back_to_playable_mp3() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    for (codec, valid_audio, expected) in [("flac-mp4", true, "FLAC"), ("mp3", true, "MP3"), ("flac-mp4", false, "MP3")] {
        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let api = Api::local_server(base.clone());
        let worker = thread::spawn(move || {
            let mut requests = Vec::new();
            loop {
                let (mut client, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&client);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let body = if path.starts_with("/get-file-info?") {
                    let (format, file) = if path.contains("quality=lossless") { (codec, "first") } else { ("mp3", "lossy") };
                    serde_json::json!({"result": {"downloadInfo": {"codec": format, "url": format!("{base}/{file}")}}})
                        .to_string()
                        .into_bytes()
                } else if path.starts_with("/tracks/7/download-info") {
                    br#"{"result":[]}"#.to_vec()
                } else if path == "/first" && valid_audio {
                    include_bytes!("../../../tests/fixtures/flac24.m4a").to_vec()
                } else {
                    assert!(matches!(path.as_str(), "/first" | "/lossy"));
                    include_bytes!("../../../tests/fixtures/silence.mp3").to_vec()
                };
                write!(client, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                client.write_all(&body).unwrap();
                let done = path == "/lossy" || (path == "/first" && expected == "FLAC");
                requests.push(path);
                if done {
                    return requests;
                }
            }
        });
        let track = crate::api::parse_track(&serde_json::json!({"id": 7, "title": "track"})).unwrap();
        let (_, mut decoder, label) = load_track(&api, &track, 0).unwrap();
        assert_eq!(label, expected);
        assert!(decoder.next().is_some());
        let requests = worker.join().unwrap();
        assert!(requests[0].contains("quality=lossless"));
        assert_eq!(requests.iter().any(|p| p.contains("download-info")), expected == "MP3");
    }
}

#[test]
fn superseded_prefetch_starts_a_new_worker() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut engine = Engine::new(tx, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    engine.api = Some(Api::local_server(format!("http://{}", server.local_addr().unwrap())));
    let track = crate::api::parse_track(&serde_json::json!({"id": 7, "title": "track"})).unwrap();
    let key = PrefetchKey::current(&track.id);
    engine.prefetching = Some(PrefetchKey { id: key.id.clone(), quality: key.quality.wrapping_add(1) });
    engine.q.queue.push_back(track);
    engine.sh().duration = 10.0;
    engine.prefetch_next();
    assert!(engine.prefetching.as_ref() == Some(&key));
    let worker = thread::spawn(move || {
        let (mut client, _) = server.accept().unwrap();
        let mut reader = BufReader::new(&client);
        let mut path = String::new();
        reader.read_line(&mut path).unwrap();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                break;
            }
        }
        write!(client, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
        path
    });
    let msg = rx.recv_timeout(Duration::from_secs(10)).expect("нет результата новой предзагрузки");
    assert!(matches!(msg, Msg::Prefetch { key: ref got, .. } if *got == key));
    let path = worker.join().unwrap();
    if key.quality == 0 {
        assert!(path.contains("quality=lossless"));
    } else {
        assert!(path.contains("/tracks/7/download-info"));
    }
}

#[test]
fn changing_quality_discards_ready_and_inflight_prefetch() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let track = crate::api::parse_track(&serde_json::json!({"id": 7, "title": "track"})).unwrap();
    let buf = Buf::from_bytes(include_bytes!("../../../tests/fixtures/silence.mp3"));
    let audio = || (buf.clone(), Decoded::open(buf.reader()).unwrap(), "MP3".into());
    let mut key = PrefetchKey::current(&track.id);
    key.quality = key.quality.wrapping_add(1);
    engine.q.queue.push_back(track.clone());
    engine.q.current = Some(track);
    engine.prefetch = Some((key.clone(), audio()));
    engine.loaded = true;
    engine.paused = false;
    engine.crossfade = Duration::from_secs(1);
    engine.sh().duration = 10.0;
    engine.held_pos = Some(9.5);
    assert!(!engine.crossfade_due(), "кроссфейд принял трек в прежнем качестве");
    engine.start_current();
    assert!(engine.prefetch.is_none() && engine.current_buf.is_none() && engine.sh().error.is_none(), "устаревший трек передан в плеер");
    engine.prefetching = Some(key.clone());
    engine.handle(Msg::Prefetch { request: engine.prefetch_request.wrapping_sub(1), key: key.clone(), res: Ok(audio()) });
    assert!(engine.prefetching.is_some() && engine.prefetch.is_none());
    engine.handle(Msg::Prefetch { request: engine.prefetch_request, key, res: Ok(audio()) });
    assert!(engine.prefetching.is_none() && engine.prefetch.is_none() && engine.current_buf.is_none());
}

#[test]
fn logout_clears_track_repeat() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.cmd(Cmd::Repeat(Repeat::One));
    e.cmd(Cmd::Logout);
    assert_eq!(e.q.repeat, Repeat::Off);
}

#[test]
fn login_retries_after_network_error() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.api = Some(Api::new(""));
    e.handle(Msg::Account(0, Err("сеть: operation timed out".into())));
    assert!(matches!(e.sh().status, Status::Failed(_)));
    assert!(e.api.is_some());
    let (at, n) = e.account_retry.expect("повтор назначен");
    assert_eq!(n, 1);
    assert!(at > Instant::now() + Duration::from_millis(1500));
    e.handle(Msg::Account(0, Err("сеть: connection refused".into())));
    assert_eq!(e.sh().status, Status::Connecting);
    assert_eq!(e.account_retry.map(|(_, n)| n), Some(2));
    e.handle(Msg::Account(0, Err("нет доступа (HTTP 401) — токен не подошёл или истёк.".into())));
    assert!(e.account_retry.is_none() && e.api.is_none());
    assert_eq!(account_retry_delay(1), Duration::from_secs(2));
    assert_eq!(account_retry_delay(5), Duration::from_secs(30));
    assert_eq!(account_retry_delay(9), Duration::from_secs(60));
}

#[test]
fn wave_back_survives_manual_next() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let track = |id: &str| crate::api::parse_track(&serde_json::json!({"id":id, "title":id})).unwrap();
    e.q.history.push(track("B"));
    let mut a = track("A");
    a.batch_id = "b".into();
    e.wave.session = "s".into();
    e.q.current = Some(a);
    e.cmd(Cmd::Prev);
    e.cmd(Cmd::Enqueue { tracks: vec![track("M")], next: true });
    e.cmd(Cmd::Next);
    assert_eq!(e.q.current.as_ref().unwrap().id, "M");
    assert_eq!(e.q.queue.front().map(|t| t.id.as_str()), Some("A"));
}

fn wave_with_manual_insert() -> QueueState {
    let track = |id: &str, explicit: bool| {
        let mut t = crate::api::parse_track(&serde_json::json!({"id":id, "title":id})).unwrap();
        t.batch_id = "wave".into();
        t.explicit = explicit;
        t
    };
    let mut q = QueueState::default();
    let mut back = track("A", false);
    back.keep_in_wave = true;
    q.queue = [back, track("R", false)].into();
    q.enqueue(vec![track("M", false), track("E", true)], true);
    q
}

#[test]
fn filtering_a_manual_insert_keeps_only_the_returned_track() {
    let mut q = wave_with_manual_insert();
    q.apply_explicit_filter(false, true, false);
    assert!(q.queue.iter().all(|t| t.keep_in_wave));
    assert_eq!(q.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["M", "A"]);
}

#[test]
fn jumping_over_a_returned_track_does_not_pin_another_recommendation() {
    let mut q = QueueState::default();
    for id in 1..=4 {
        let mut t = crate::api::parse_track(&serde_json::json!({"id":id,"title":"t"})).unwrap();
        t.batch_id = "b".into();
        q.queue.push_back(t);
    }
    for track in q.queue.iter_mut().take(2) { track.keep_in_wave = true; }
    assert!(q.jump(2));
    assert_eq!(q.pop_next().0.unwrap().id, "3");
    q.retain_wave_refresh();
    assert!(q.queue.is_empty());
}

#[test]
fn wave_skip_keeps_tracks_returned_by_back() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let t = |id: u32| {
        let mut t = crate::api::parse_track(&serde_json::json!({"id": id, "title": "t"})).unwrap();
        t.batch_id = "b".into();
        t
    };
    e.wave.session = "s".into();
    e.q.queue = VecDeque::from([t(2), t(3), t(9)]);
    for track in e.q.queue.iter_mut().take(2) { track.keep_in_wave = true; }
    e.play_from_queue();
    e.refresh_wave();
    assert_eq!(e.q.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["3"]);
}

#[test]
fn enqueued_list_keeps_its_order() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let t = |id: u32| crate::api::parse_track(&serde_json::json!({"id": id, "title": "t"})).unwrap();
    let ids = |e: &Engine| e.q.queue.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
    e.q.queue.push_back(t(1));
    e.cmd(Cmd::Enqueue { tracks: vec![t(2), t(3)], next: true });
    assert_eq!(ids(&e), ["2", "3", "1"]);
    e.cmd(Cmd::Enqueue { tracks: vec![t(4), t(5)], next: false });
    assert_eq!(ids(&e), ["2", "3", "1", "4", "5"]);
}

#[test]
fn logout_clears_restored_playback_flag() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.sh().resumed = true;
    e.cmd(Cmd::Logout);
    assert!(!e.sh().resumed);
}

#[test]
fn closing_while_restored_track_loads_keeps_ynison_position() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let track = crate::api::parse_track(&serde_json::json!({"id": 7, "title": "Track", "durationMs": 120000})).unwrap();
    engine.apply_resume(Resume {
        source: Source::Wave, tracks: vec![track], index: 0, position: 37.5, repeat: Repeat::Off, order: None,
    });
    assert!(!engine.loaded);
    let now = engine.ynison_now().unwrap();
    assert_eq!(now.playback.progress_ms, 37_500);
}

#[test]
fn seek_keeps_latest_position_until_audio_acknowledges_it() {
    let (tx, rx) = mpsc::channel();
    let mut e = Engine::new(tx.clone(), Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let player = Player { tx: tx.into(), source_request: Default::default(), shared: e.shared.clone(), likes: e.likes.clone(), dislikes: e.dislikes.clone(), eq: e.eq.clone() };
    e.loaded = true;
    e.held_pos = Some(10.0);
    e.sh().track = crate::api::parse_track(&serde_json::json!({"id": 1, "title": "seek"}));
    e.sh().duration = 100.0;

    for seconds in [80.0, 20.0] {
        assert_eq!(player.seek(seconds), Some(seconds));
        e.sync();
        assert_eq!(player.state().position, seconds);
    }
    e.handle(rx.recv().unwrap());
    e.sync();
    assert_eq!(e.held_pos, Some(10.0));
    assert_eq!(player.state().position, 20.0);
    e.handle(rx.recv().unwrap());
    e.sync();
    assert_eq!(e.held_pos, Some(20.0));
    e.held_pos = Some(21.0);
    e.sync();
    assert_eq!(player.state().position, 21.0);

    player.seek(90.0);
    e.gen += 1;
    e.held_pos = Some(0.0);
    e.handle(rx.recv().unwrap());
    e.sync();
    assert_eq!(player.state().position, 0.0);
}

#[test]
fn dislike_survives_an_earlier_like_reply() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let (bg, _jobs) = mpsc::channel();
    e.bg = bg;
    e.api = Some(Api::new(""));
    e.uid = "account".into();
    let track = crate::api::parse_track(&serde_json::json!({"id": 7, "title": "Track"})).unwrap();
    e.q.current = Some(track.clone());
    e.toggle_like(track, None);
    e.cmd(Cmd::Dislike(None));
    e.handle(Msg::ReactionFinished { uid: "account".into(), id: "7".into(), seq: 1, kind: Reaction::Like, remove: false, result: Ok(()) });
    assert!(!e.likes.lock().unwrap().contains("7"));
    assert!(e.dislikes.lock().unwrap().contains("7"));
    e.handle(Msg::Likes(0, Ok(vec!["7".into()])));
    assert!(!e.likes.lock().unwrap().contains("7"));
    e.handle(Msg::ReactionFinished {
        uid: "account".into(),
        id: "7".into(),
        seq: 2,
        kind: Reaction::Dislike,
        remove: false,
        result: Err("offline".into()),
    });
    assert!(e.likes.lock().unwrap().contains("7"));
    assert!(!e.dislikes.lock().unwrap().contains("7"));
}

#[test]
fn queued_likes_keep_the_last_saved_state_on_error() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let (bg, _jobs) = mpsc::channel();
    e.bg = bg;
    e.api = Some(Api::new(""));
    e.uid = "account".into();
    let track = crate::api::parse_track(&serde_json::json!({"id": 7, "title": "Track"})).unwrap();
    let reply = |seq, remove, result| Msg::ReactionFinished { uid: "account".into(), id: "7".into(), seq, kind: Reaction::Like, remove, result };
    e.toggle_like(track.clone(), None);
    e.toggle_like(track.clone(), None);
    e.handle(reply(1, false, Ok(())));
    assert!(!e.likes.lock().unwrap().contains("7"));
    e.handle(reply(2, true, Err("offline".into())));
    assert!(e.likes.lock().unwrap().contains("7"));
    e.toggle_like(track, None);
    e.handle(reply(3, true, Ok(())));
    e.handle(Msg::Likes(0, Ok(vec!["7".into(), "9".into()])));
    let likes = e.likes.lock().unwrap();
    assert!(!likes.contains("7"));
    assert!(likes.contains("9"));
}

#[test]
fn unshuffle_restores_deferred_list_order() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let tracks = ["A", "B", "C", "D"].map(|id| {
        crate::api::parse_track(&serde_json::json!({"id":id, "title":id, "explicit":true})).unwrap()
    });
    e.q.prepare_play_list(tracks.into(), 0, After::Loop);
    e.q.shuffle = true;
    let list = e.q.list.as_ref().unwrap();
    e.q.queue = [1, 3, 0, 2].map(|i| list.all[i].clone()).into();
    e.q.defer_explicit();
    assert!(e.q.queue.is_empty());
    e.q.set_shuffle(false);
    assert_eq!(e.q.list.unwrap().deferred.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["B", "C", "D", "A"]);
}

#[test]
fn explicit_filter_survives_repeat_and_previous() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let blocked = crate::api::parse_track(&serde_json::json!({"id":1,"title":"E","explicit":true})).unwrap();
    let allowed = crate::api::parse_track(&serde_json::json!({"id":2,"title":"A"})).unwrap();
    let mut wave = wave_with_manual_insert();
    let previous = crate::api::ALLOW_EXPLICIT.swap(false, std::sync::atomic::Ordering::Relaxed);
    let next = wave.pop_next().0;
    wave.retain_wave_refresh();
    engine.q.list = Some(ListPlay { deferred: VecDeque::new(), all: vec![blocked.clone(), allowed.clone()], after: After::Loop });
    engine.q.repeat = Repeat::All;
    engine.play_from_queue();
    let repeated = engine.q.current.take().map(|t| t.id);
    engine.q.history = vec![allowed, blocked];
    engine.prev();
    let previous_track = engine.q.current.take().unwrap().id;
    let explicit = engine.q.list.as_ref().unwrap().all[0].clone();
    engine.q.list.as_mut().unwrap().all = vec![explicit.clone()];
    engine.q.list.as_mut().unwrap().after = After::Wave(Source::Wave);
    engine.q.repeat = Repeat::Off;
    engine.q.queue = VecDeque::from([explicit]);
    engine.play_from_queue();
    engine.set_allow_explicit(true);
    engine.cmd(Cmd::PlayPause);
    let resumed = engine.q.current.take().map(|t| t.id);
    crate::api::ALLOW_EXPLICIT.store(false, std::sync::atomic::Ordering::Relaxed);
    let kept = engine.q.list.as_ref().unwrap().all[0].clone();
    let mut other = kept.clone();
    other.id = "3".into();
    engine.q.current = Some(kept.clone());
    engine.cmd(Cmd::PlayList { source: Source::Wave, tracks: vec![other, kept], start: 1, after: After::Loop });
    let still = engine.q.current.as_ref().map(|t| t.id.clone());
    let told = engine.sh().error.is_some();
    crate::api::ALLOW_EXPLICIT.store(previous, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(next.unwrap().id, "M");
    assert_eq!(wave.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["A"]);
    assert_eq!(still.as_deref(), Some("1"));
    assert!(told);
    assert_eq!(resumed.as_deref(), Some("1"));
    assert_eq!(repeated.as_deref(), Some("2"));
    assert_eq!(previous_track, "2");
}

#[test]
fn pause_releases_the_playback_stream() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let Some(before) = crate::audio::output::our_playback_streams() else { return };
    if engine.ensure_audio(None).is_err() {
        return;
    }
    engine.loaded = true;
    engine.paused = false;
    std::thread::sleep(std::time::Duration::from_millis(400));
    let during = crate::audio::output::our_playback_streams().expect("pw-dump");
    engine.cmd(Cmd::PlayPause);
    std::thread::sleep(std::time::Duration::from_millis(400));
    let after = crate::audio::output::our_playback_streams().expect("pw-dump");
    assert!(during > before, "выход не открылся: было {before}, стало {during}");
    assert!(engine.audio.is_none(), "пауза оставила звуковую карту открытой");
    assert!(engine.held_pos.is_some(), "пауза не запомнила позицию");
    assert_eq!(after, before, "после паузы поток PipeWire остался: {after}");
}

#[test]
fn wave_rejects_list_repeat() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.cmd(Cmd::Repeat(Repeat::All));
    assert_eq!(e.q.repeat, Repeat::Off);
    e.set_source(Source::List { kind: crate::player::ListKind::Album, id: "1".into(), title: String::new() });
    e.cmd(Cmd::Repeat(Repeat::All));
    assert_eq!(e.q.repeat, Repeat::All);
    e.set_source(Source::Seed { station: "artist:5".into(), header: String::new(), title: String::new() });
    e.cmd(Cmd::Repeat(Repeat::All));
    assert_eq!(e.q.repeat, Repeat::Off);
}

#[test]
fn failed_output_keeps_the_track_and_play_opens_it_again() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let track = crate::api::parse_track(&serde_json::json!({"id": 7, "title": "Track", "durationMs": 120000})).unwrap();
    engine.q.current = Some(track);
    engine.paused = false;
    let buf = Buf::from_bytes(include_bytes!("../../../tests/fixtures/silence.mp3"));
    let audio = (buf.clone(), Decoded::open(buf.reader()).unwrap(), "MP3".into());
    use crate::api::ynison::{Session, Update};
    let (session, updates, _events) = Session::channel();
    engine.ynison.session = Some(session);
    engine.ynison.remote_load = Some((engine.gen, false));
    engine.play_loaded(audio);
    if engine.audio.is_some() {
        // Звуковая карта открылась: неудачи с выходом не было. Сразу отпускаем её — другие
        // тесты считают потоки PipeWire этого процесса.
        engine.audio = None;
        return;
    }
    assert!(matches!(updates.try_recv(), Ok((_, Update::Status(s))) if s.paused), "телефон не получил паузу");
    assert!(updates.try_recv().is_err());
    assert!(engine.loaded, "трек потерян после неудачи с выходом");
    assert!(engine.current_buf.is_some(), "скачанный трек не оставлен");
    assert!(engine.paused, "неудача с выходом оставила плеер играющим");
    let told = engine.sh().error.as_ref().map(|(e, _)| e.clone()).unwrap_or_default();
    assert_eq!(told, super::output::NO_OUTPUT, "нет подсказки про выход");
    // Play снова пробует открыть выход.
    engine.cmd(Cmd::Resume);
    assert!(engine.sh().error.is_some(), "Play не повторил попытку открыть выход");
}

#[test]
fn auth_401_fails_immediately_and_update_token_restores_session() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let t1 = crate::api::parse_track(&serde_json::json!({"id": 1, "title": "One", "durationMs": 120000})).unwrap();
    let t2 = crate::api::parse_track(&serde_json::json!({"id": 2, "title": "Two", "durationMs": 120000})).unwrap();
    e.api = Some(Api::new("old"));
    e.uid = "u1".into();
    e.sh().status = Status::Ready;
    e.q.current = Some(t1);
    e.q.queue.push_back(t2);
    e.paused = false;

    // 401 при загрузке трека сразу переводит статус в Failed и не проматывает очередь.
    e.on_load_error("нет доступа (HTTP 401 Unauthorized) — токен не подошёл или истёк.".into());
    assert!(matches!(e.sh().status, Status::Failed(_)));
    assert!(e.paused);
    assert_eq!(e.q.current.as_ref().map(|t| t.id.as_str()), Some("1"));
    assert_eq!(e.errors_in_row, 0);

    // Обновление токена заменяет Api и возвращает Ready без потери трека и очереди.
    let mut api = Api::local_server("http://127.0.0.1:0".into());
    api.set_test_token("fresh");
    e.update_api(api);
    assert_eq!(e.api.as_ref().map(Api::token), Some("fresh"));
    assert_eq!(e.sh().status, Status::Ready);
    assert_eq!(e.q.current.as_ref().map(|t| t.id.as_str()), Some("1"));
    assert_eq!(e.q.queue.len(), 1);
}

#[test]
fn logout_resets_engine_state_and_drops_stale_account_reply() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.api = Some(Api::new("old"));
    e.uid = "u1".into();
    e.errors_in_row = 5;
    e.progress.insert("ep1".into(), 42.0);
    e.wave.tune = Some(vec!["settingMoodEnergy:fun".into()]);
    {
        let mut s = e.sh();
        s.status = Status::Ready;
        s.has_plus = true;
        s.error = Some(("old err".into(), Instant::now()));
    }
    let stale_gen = e.account_generation;

    e.cmd(Cmd::Logout);
    assert_eq!(e.errors_in_row, 0);
    assert!(e.progress.is_empty());
    assert!(e.wave.tune.is_none());
    assert_eq!(e.sh().status, Status::LoggedOut);
    assert!(!e.sh().has_plus);
    assert!(e.sh().error.is_none());

    // Запоздалый ответ /account/status от прошлой сессии не возвращает вход обратно.
    e.handle(Msg::Account(stale_gen, Ok(crate::api::Account { uid: "u1".into(), login: "user".into(), has_plus: true })));
    assert_eq!(e.sh().status, Status::LoggedOut);
    assert!(e.uid.is_empty());
}

#[test]
fn wave_drops_list_repeat_and_keeps_track_repeat() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    engine.q.repeat = Repeat::All;
    engine.cmd(Cmd::Wave(Source::Wave));
    let after_list = engine.q.repeat;
    engine.cmd(Cmd::Repeat(Repeat::One));
    engine.cmd(Cmd::Wave(Source::Seed { station: "activity:road-trip".into(), header: String::new(), title: String::new() }));
    assert_eq!(after_list, Repeat::Off);
    assert_eq!(engine.q.repeat, Repeat::One);
}

/// Сетевой тест: ссылка на поток → скачивание → декодирование (без токена — 30-сек превью).
#[test]
#[ignore]
fn stream_and_decode() {
    let api = Api::new("");
    let link = api.stream_url("57703", 0).expect("stream url");
    let bytes = api.fetch_bytes(&link.url).expect("download");
    assert!(bytes.len() > 50_000);
    let dec = Decoded::open(Cursor::new(bytes)).expect("decode");
    let samples = dec.take(44100).count();
    assert!(samples > 1000);
}

fn wave_batch(ids: &[&str]) -> crate::api::Batch {
    let tracks = ids.iter().map(|id| {
        crate::api::parse_track(&serde_json::json!({"id": id, "title": id})).unwrap()
    }).collect();
    crate::api::Batch { tracks, liked: vec![], batch_id: "batch".into(), session: "station".into(), seeds: vec![] }
}

#[test]
fn wave_rejects_recent_and_duplicate_songs() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.q.current = wave_batch(&["current"]).tracks.pop();
    e.q.history = wave_batch(&["old"]).tracks;
    for _ in 0..3 {
        e.on_batch(wave_batch(&["old", "current"]), false);
    }
    assert!(e.q.queue.is_empty());
    assert!(e.wave.retry_at.is_some());
    e.on_batch(wave_batch(&["old", "new", "new", "another"]), false);
    assert_eq!(e.q.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["new", "another"]);
}

#[test]
fn wave_restart_keeps_manual_next() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.q.current = wave_batch(&["current"]).tracks.pop();
    e.start_wave(Source::Wave, true);
    e.cmd(Cmd::Enqueue { tracks: wave_batch(&["manual"]).tracks, next: true });
    e.on_batch(wave_batch(&["current", "next"]), true);
    assert_eq!(e.q.current.unwrap().id, "manual");
    assert_eq!(e.q.queue.front().unwrap().id, "next");
}

#[test]
fn wave_skips_saved_ids_and_restarts_stale_session() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.wave.recent.push("old:album".into());
    for _ in 0..3 {
        e.on_batch(wave_batch(&["old"]), false);
    }
    assert!(e.wave.session.is_empty() && e.wave.retry_at.is_some());
    e.on_batch(wave_batch(&["fresh"]), false);
    assert_eq!(e.q.current.unwrap().id, "fresh");
}


#[cfg(all(windows, feature = "asio"))]
fn test_engine(driver: Option<String>) -> Engine {
    let (tx, _) = mpsc::channel();
    let mut engine = Engine::new(tx, Arc::default(), Arc::default(), Arc::new(|| {}), Arc::default());
    engine.asio_driver = driver;
    engine.q.current = crate::api::parse_track(&serde_json::json!({ "id": "1", "title": "Тест" }));
    engine.volume = 0.0;
    engine
}

#[cfg(all(windows, feature = "asio"))]
fn wait_for_audio(e: &Engine, start: f32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while e.pos() < start + 0.1 && Instant::now() < deadline { thread::sleep(Duration::from_millis(10)); }
    assert!(e.pos() >= start + 0.1, "position {}, expected progress from {start}", e.pos());
}

#[cfg(all(windows, feature = "asio"))]
fn check_crossfade_and_reopen(engine: &mut Engine, buf: &Arc<Buf>) {
    let next = engine.q.queue.front().unwrap().id.clone();
    engine.prefetch = Some((PrefetchKey { id: next.clone(), quality: crate::api::QUALITY.load(std::sync::atomic::Ordering::Relaxed) }, (buf.clone(), Decoded::open(buf.reader()).unwrap(), "MP3".into())));
    engine.cmd(Cmd::Crossfade(Duration::from_millis(300)));
    let end = engine.pos() + 0.2;
    engine.sh().duration = end;
    assert!(engine.crossfade_due());
    engine.tick();
    assert_eq!(engine.q.current.as_ref().unwrap().id, next);
    assert!(engine.fading.is_some());
    wait_for_audio(engine, 0.0);
    engine.change_output(None, true);
    assert!(engine.sh().audio_output_error.is_none());
    assert!(engine.fading.is_none());
    wait_for_audio(engine, engine.position_base.as_secs_f32());
}

#[cfg(all(windows, feature = "asio"))]
#[test]
#[ignore = "requires a Windows audio output and an MP3 fixture"]
fn crossfade_and_reopen_on_wasapi() {
    let buf = Buf::from_bytes(&std::fs::read(std::env::var_os("YAMUSIC_TEST_AUDIO").unwrap()).unwrap());
    let mut engine = test_engine(None);
    engine.paused = true;
    engine.wave.played_station = crate::api::WAVE.into();
    engine.q.current.as_mut().unwrap().batch_id = "wave".into();
    engine.play_loaded((buf.clone(), Decoded::open(buf.reader()).unwrap(), "MP3".into()));
    assert!(engine.wave.recent.is_empty());
    engine.cmd(Cmd::Resume);
    assert_eq!(engine.wave.recent, ["1"]);
    let next = crate::api::parse_track(&serde_json::json!({ "id": "2", "title": "Следующий" })).unwrap();
    engine.q.queue.push_back(next);
    assert!(engine.seek_to(3.0));
    wait_for_audio(&engine, 3.0);
    assert!(matches!(engine.audio, Some(Output::System { .. })));
    check_crossfade_and_reopen(&mut engine, &buf);
}

#[cfg(all(windows, feature = "asio"))]
#[test]
#[ignore = "requires a free ASIO device and an MP3 fixture"]
fn switch_live_outputs_on_hardware() {
    use rodio::Source as _;
    let name = std::env::var("YAMUSIC_TEST_ASIO").unwrap();
    let buf = Buf::from_bytes(&std::fs::read(std::env::var_os("YAMUSIC_TEST_AUDIO").unwrap()).unwrap());
    let mut engine = test_engine(None);
    engine.paused = false;
    engine.play_loaded((buf.clone(), Decoded::open(buf.reader()).unwrap(), "MP3".into()));
    wait_for_audio(&engine, 0.0);
    let next = crate::api::parse_track(&serde_json::json!({ "id": "2", "title": "Следующий" })).unwrap();
    engine.q.queue.push_back(next);
    engine.wave.played_station = crate::api::WAVE.into();
    engine.wave.recent = vec!["history marker".into()];
    engine.eq.set(true, 0.8, &[1.0; 10]);
    let eq = engine.eq.clone();
    assert!(engine.seek_to(3.0));
    wait_for_audio(&engine, 3.0);
    let before = engine.pos();
    let start = Instant::now();
    engine.change_output(Some(name.clone()), true);
    assert!(engine.sh().audio_output_error.is_none(), "{:?}", engine.sh().audio_output_error);
    assert_eq!(engine.asio_driver.as_deref(), Some(name.as_str()));
    eprintln!("WASAPI -> ASIO {:?}, position {before} -> {}", start.elapsed(), engine.pos());
    assert!((engine.pos() - before).abs() < 0.2);
    wait_for_audio(&engine, before);
    let Some(Output::Asio(stream)) = engine.audio.as_mut() else { panic!("expected ASIO"); };
    let start = Instant::now();
    assert_eq!(stream.sample_rate(), Decoded::open(buf.reader()).unwrap().sample_rate());
    let initial = stream.callback_count();
    while start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(250));
        assert!(!stream.needs_reopen(), "ASIO reset or callback timeout");
    }
    let blocks = stream.callback_count().wrapping_sub(initial);
    eprintln!("ASIO processed {blocks} buffers in {:?}", start.elapsed());
    assert!(blocks > 0);
    engine.cmd(Cmd::PlayPause);
    thread::sleep(Duration::from_millis(80));
    let paused = engine.pos();
    engine.change_output(Some("yamusic absent device".into()), true);
    assert!(engine.sh().audio_output_error.is_some());
    assert_eq!(engine.asio_driver.as_deref(), Some(name.as_str()));
    assert!(engine.audio.is_none());
    engine.cmd(Cmd::Resume);
    assert!(matches!(engine.audio, Some(Output::Asio(_))));
    wait_for_audio(&engine, paused);
    engine.cmd(Cmd::Pause);
    let paused = engine.pos();
    engine.change_output(None, true);
    assert!(engine.sh().audio_output_error.is_none());
    assert!(engine.audio.is_none());
    assert_eq!(engine.pos(), paused);
    engine.cmd(Cmd::Resume);
    assert!(matches!(engine.audio, Some(Output::System { .. })));
    wait_for_audio(&engine, paused);
    assert_eq!(engine.sink().unwrap().volume(), 0.0);
    assert_eq!(engine.q.queue.front().unwrap().id, "2");
    assert_eq!(engine.wave.recent, ["history marker"]);
    assert!(Arc::ptr_eq(engine.current_buf.as_ref().unwrap(), &buf));
    assert!(Arc::ptr_eq(&engine.eq, &eq));
    // Имитируем остановку WASAPI на том же устройстве.
    let (stalled, _undrained_source) = Sink::new_idle();
    stalled.append(rodio::source::Zero::<f32>::new(2, 44100));
    engine.sink = Some(stalled);
    engine.out_checked = Instant::now() - Duration::from_secs(1);
    engine.tick();
    thread::sleep(Duration::from_millis(3200));
    engine.tick();
    wait_for_audio(&engine, engine.position_base.as_secs_f32());

    // Оба трека кроссфейда играют через тот же физический ASIO-драйвер.
    engine.change_output(Some(name), true);
    assert!(matches!(engine.audio, Some(Output::Asio(_))));
    check_crossfade_and_reopen(&mut engine, &buf);
}

#[cfg(all(windows, feature = "asio"))]
#[test]
#[ignore = "requires a free Cayin ASIO driver"]
fn asio_finishes_before_switching_track_rate() {
    let name = std::env::var("YAMUSIC_TEST_ASIO").unwrap();
    let cd = Buf::from_bytes(include_bytes!("../../../../../tests/fixtures/silence-44100.flac"));
    let studio = Buf::from_bytes(include_bytes!("../../../../../tests/fixtures/native.flac"));
    let audio = |buf: &Arc<Buf>| (buf.clone(), Decoded::open(buf.reader()).unwrap(), "FLAC".into());
    let mut engine = test_engine(Some(name));
    engine.paused = false;
    engine.play_loaded(audio(&cd));
    for (i, (old, new, buf)) in [(44100, 48000, &studio), (48000, 44100, &cd)].into_iter().enumerate() {
        assert_eq!(engine.audio.as_ref().unwrap().sample_rate(), old);
        let id = (i + 2).to_string();
        let track = crate::api::parse_track(&serde_json::json!({"id": id, "title": "next", "durationMs": 340})).unwrap();
        engine.q.queue.push_back(track);
        engine.prefetch = Some((PrefetchKey { id: id.clone(), quality: crate::api::QUALITY.load(std::sync::atomic::Ordering::Relaxed) }, audio(buf)));
        engine.crossfade = Duration::from_millis(80);
        // Длительность в метаданных уже допускает наложение, а звук ещё играет.
        engine.sh().duration = 0.35;
        engine.position_base = Duration::from_millis(290);
        assert!(!engine.crossfade_due(), "overlap would truncate the old rate");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !engine.sink().unwrap().empty() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        engine.tick();
        assert_ne!(engine.q.current.as_ref().unwrap().id, id);
        assert!(matches!(&engine.audio, Some(Output::Asio(s)) if s.draining()));
        while engine.q.current.as_ref().unwrap().id != id {
            engine.tick();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(engine.fading.is_none());
        assert_eq!(engine.audio.as_ref().unwrap().sample_rate(), new);
        eprintln!("ASIO {old} -> {new} Hz");
    }
    // Драйвер Cayin не поддерживает эту частоту. Два таких трека и перемотка
    // используют тот же поток с пересчётом на фактическую частоту устройства.
    let odd = Buf::from_bytes(include_bytes!("../../../../../tests/fixtures/silence-37013.flac"));
    engine.play_loaded(audio(&odd));
    assert_eq!(engine.track_rate, Some(37013));
    let rate = engine.audio.as_ref().unwrap().sample_rate();
    assert_eq!(rate, 44100);
    wait_for_audio(&engine, 0.0);
    let callbacks = |e: &Engine| match e.audio.as_ref().unwrap() {
        Output::Asio(s) => s.callback_count(),
        _ => panic!("expected ASIO"),
    };
    let count = callbacks(&engine);
    engine.play_loaded(audio(&odd));
    assert!(engine.seek_to(0.1));
    assert!(callbacks(&engine) >= count && count > 0);
    eprintln!("ASIO 37013 Hz -> {rate} Hz, использован действующий поток");

    // Отказ при смене частоты виден пользователю. Когда драйвер вернётся,
    // следующий трек откроет его с частотой декодера.
    let preferred = engine.asio_driver.replace("yamusic absent device".into());
    engine.stop_audio();
    engine.play_loaded(audio(&studio));
    assert!(matches!(engine.audio, Some(Output::System { .. })));
    assert!(engine.sh().audio_output_error.as_ref().is_some_and(|(msg, _)| msg.contains("системный выход")));
    engine.asio_driver = preferred;
    engine.stop_audio();
    engine.play_loaded(audio(&studio));
    assert!(matches!(engine.audio, Some(Output::Asio(ref s)) if s.sample_rate() == 48000));
    assert!(engine.sh().audio_output_error.is_none());
}


#[test]
fn wave_suspends_single_track_repeat_from_a_list() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let album = Source::List { kind: crate::player::ListKind::Album, id: "1".into(), title: "Album".into() };
    engine.set_source(album.clone());
    engine.cmd(Cmd::Repeat(Repeat::One));
    engine.start_wave(Source::Wave, true);
    engine.sync();
    assert_eq!(engine.sh().repeat, Repeat::Off);
    engine.set_source(album);
    engine.sync();
    assert_eq!(engine.sh().repeat, Repeat::One);
}
#[test]
fn first_play_keeps_pending_wave_and_reports_loading() {
    let (tx, _) = mpsc::channel();
    let mut engine = Engine::new(tx, Arc::default(), Arc::default(), Arc::new(|| {}), Arc::default());
    engine.sh().status = Status::Ready;
    engine.wave.fetching = true;
    let generation = engine.wave.batch_gen;
    engine.cmd(Cmd::Resume);
    engine.sync();
    assert_eq!(engine.wave.batch_gen, generation);
    assert!(engine.sh().loading);
    assert!(!engine.sh().paused);
}

#[test]
fn explicit_pause_and_play_are_idempotent_during_download() {
    let (tx, _) = mpsc::channel();
    let mut engine = Engine::new(tx, Arc::default(), Arc::default(), Arc::new(|| {}), Arc::default());
    engine.sh().loading = true;
    for (cmd, paused) in [(Cmd::Resume, false), (Cmd::Resume, false), (Cmd::Pause, true), (Cmd::Pause, true)] {
        engine.cmd(cmd);
        engine.sync();
        let state = engine.sh();
        assert_eq!(state.paused, paused);
        assert_eq!(state.can_pause(), !paused);
        assert!(!state.playing);
        assert!(state.loading);
    }
}
#[test]
fn next_track_notifies_with_text_before_audio_is_ready() {
    let (tx, _) = mpsc::channel();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let observed = shared.clone();
    let (events, rx) = mpsc::channel();
    let notify = Arc::new(move || {
        let state = observed.lock().unwrap();
        if let Some(track) = &state.track {
            events.send((track.title.clone(), track.artists.clone(), state.loading)).unwrap();
        }
    });
    let mut engine = Engine::new(tx, shared, Arc::default(), notify, Arc::default());
    engine.q.current = crate::api::parse_track(&serde_json::json!({
        "id": "2", "title": "Новый трек", "artists": [{ "id": "3", "name": "Исполнитель" }]
    }));
    engine.start_current();
    assert_eq!(rx.try_recv(), Ok(("Новый трек".into(), "Исполнитель".into(), true)));
}

#[cfg(all(windows, feature = "asio"))]
#[test]
fn audio_wait_dispatches_windows_messages() {
    use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::{KillTimer, SetTimer}};
    thread_local! { static DISPATCHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
    unsafe extern "system" fn on_timer(window: HWND, _: u32, id: usize, _: u32) {
        unsafe { KillTimer(window, id); }
        DISPATCHED.set(true);
    }
    let (tx, rx) = mpsc::channel();
    let tx = AudioSender::from(tx);
    let timer = unsafe { SetTimer(std::ptr::null_mut(), 0, 10, Some(on_timer)) };
    assert_ne!(timer, 0);
    assert!(matches!(tx.recv(&rx, Duration::from_millis(200)), Err(RecvTimeoutError::Timeout)));
    assert!(DISPATCHED.get());
}
#[cfg(all(test, target_os = "linux"))]
#[test]
fn ordered_seeks_follow_the_loading_track() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let track = crate::api::parse_track(&serde_json::json!({"id": 7, "title": "A"})).unwrap();
    engine.q.history.push(track);
    engine.cmd(Cmd::Prev);
    let id = crate::player::track_path("7");
    engine.cmd(Cmd::SeekTrack(id, 30_000_000));
    engine.cmd(Cmd::SeekBy(2.0));
    assert_eq!(engine.pos(), 32.0);
    engine.start_current();
    assert_eq!(engine.pos(), 0.0);
}

#[test]
fn late_account_reply_after_logout_keeps_media_closed() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let generation = e.account_generation;
    e.cmd(Cmd::Logout);
    e.handle(Msg::Account(generation, Ok(crate::api::Account { uid: "old".into(), login: "old".into(), has_plus: false })));
    assert_eq!(e.sh().status, Status::LoggedOut);
}

#[test]
fn wave_retry_preserves_the_pending_start() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.q.current = wave_batch(&["current"]).tracks.pop();
    e.start_wave(Source::Wave, true);
    for _ in 0..3 {
        e.on_batch(wave_batch(&["current"]), true);
    }
    assert!(e.wave.retry_at.unwrap() > Instant::now());
    e.wave.retry_at = Some(Instant::now());
    e.tick();
    assert!(e.wave.starting && e.wave.retry_at.is_none());
    e.handle(Msg::Batch { res: Ok(wave_batch(&["next"])), gen: e.wave.batch_gen, replace: true });
    assert_eq!(e.q.current.unwrap().id, "next");
}

#[test]
fn artist_station_can_reuse_history_only_after_two_retries() {
    let mut e = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.set_source(Source::Seed { station: "artist:7".into(), header: String::new(), title: String::new() });
    e.q.history = wave_batch(&["only"]).tracks;
    for _ in 0..2 {
        e.on_batch(wave_batch(&["only"]), false);
        assert!(e.q.current.is_none());
    }
    e.on_batch(wave_batch(&["only"]), false);
    assert_eq!(e.q.current.unwrap().id, "only");
}

#[test]
fn regression_paused_wave() {
    let mut e = queue_engine();
    e.wave.played_station = crate::api::WAVE.into();
    e.paused = true;
    let mut t = wave_batch(&["unheard"]).tracks.pop().unwrap();
    t.batch_id = "b".into();
    e.q.current = Some(t);
    let buf = Buf::from_bytes(include_bytes!("../../../tests/fixtures/silence.mp3"));
    let dec = Decoded::open(buf.reader()).unwrap();
    e.play_loaded((buf, dec, "mp3".into()));

    assert!(e.wave.recent.is_empty());
}

#[test]
fn regression_unshuffle() {
    let mut e = queue_engine();
    e.q.prepare_play_list(wave_batch(&["A", "B", "C", "D"]).tracks, 2, After::Loop);
    e.q.current = e.q.queue.pop_front();
    e.q.shuffle = true;
    e.q.enqueue(wave_batch(&["manual"]).tracks, true);
    e.q.set_shuffle(false);
    assert_eq!(e.q.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["manual", "D", "A", "B"]);
}

#[test]
#[cfg(target_os = "linux")]
fn regression_relative_seek() {
    let mut e = queue_engine();
    e.q.current = wave_batch(&["A"]).tracks.pop();
    e.resume_at = Some(("A".into(), 37.5));
    e.cmd(Cmd::SeekBy(2.0));
    assert_eq!(e.pos(), 39.5);
}

fn queue_engine() -> Engine {
    Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default())
}

#[test]
fn regression_wave_does_not_skip_manual() {
    let mut e = queue_engine();
    e.q.current = wave_batch(&["A"]).tracks.pop();
    e.start_wave(Source::Wave, true);
    e.handle(Msg::Batch { res: Err("offline".into()), gen: e.wave.batch_gen, replace: true });
    e.cmd(Cmd::Enqueue { tracks: wave_batch(&["M"]).tracks, next: true });
    e.cmd(Cmd::Next);
    assert_eq!(e.q.current.as_ref().unwrap().id, "M");
    e.handle(Msg::Batch { res: Ok(wave_batch(&["B"])), gen: e.wave.batch_gen, replace: true });
    assert_eq!(e.q.current.unwrap().id, "M");
}

#[test]
fn regression_wave_back() {
    let mut e = queue_engine();
    e.q.history = wave_batch(&["B"]).tracks;
    let mut a = wave_batch(&["A"]).tracks.pop().unwrap();
    a.batch_id = "b".into();
    e.wave.session = "s".into();
    e.q.current = Some(a);
    e.cmd(Cmd::Prev);
    e.cmd(Cmd::Enqueue { tracks: wave_batch(&["M"]).tracks, next: true });
    e.cmd(Cmd::Next);
    assert_eq!(e.q.queue.front().map(|t| t.id.as_str()), Some("A"));
}

#[test]
fn regression_wave_repeat() {
    let mut e = queue_engine();
    e.cmd(Cmd::Repeat(Repeat::All));
    assert_eq!(e.q.repeat, Repeat::Off);
}

#[test]
fn regression_wave_explicit() {
    let mut e = queue_engine();
    e.wave.retry_at = Some(Instant::now() + Duration::from_secs(5));
    e.wave.stale_batches = 3;
    e.set_allow_explicit(crate::api::allow_explicit());
    assert!(e.wave.retry_at.is_none() && e.wave.stale_batches == 0);
}

#[test]
fn regression_wave_logout() {
    let mut e = queue_engine();
    e.sh().resumed = true;
    e.cmd(Cmd::Logout);
    assert!(!e.sh().resumed);
}

#[test]
#[cfg(target_os = "linux")]
fn regression_seek_past_end() {
    let mut e = queue_engine();
    e.q.current = wave_batch(&["A"]).tracks.pop();
    e.q.current.as_mut().unwrap().duration_ms = 120000;
    e.q.queue.extend(wave_batch(&["B"]).tracks);
    e.held_pos = Some(110.0);
    e.cmd(Cmd::SeekBy(30.0));
    assert_eq!(e.q.current.unwrap().id, "B");
}

#[test]
fn regression_logout_repeat() {
    let mut e = queue_engine();
    e.cmd(Cmd::Repeat(Repeat::One));
    e.cmd(Cmd::Logout);
    assert_eq!(e.q.repeat, Repeat::Off);
}

#[test]
fn regression_deferred() {
    let mut e = queue_engine();
    e.q.prepare_play_list(wave_batch(&["A", "B", "C", "D"]).tracks, 0, After::Loop);
    e.q.shuffle = true;
    let list = e.q.list.as_mut().unwrap();
    list.deferred = [1, 3, 0, 2].map(|i| list.all[i].clone()).into();
    e.q.set_shuffle(false);
    assert_eq!(e.q.list.unwrap().deferred.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["B", "C", "D", "A"]);
}

#[test]
fn regression_repeat_after_wave() {
    let mut e = queue_engine();
    let album = |id: &str| Source::List { kind: crate::player::ListKind::Album, id: id.into(), title: id.into() };
    e.set_source(album("1"));
    e.cmd(Cmd::Repeat(Repeat::All));
    e.set_source(Source::Wave);
    e.set_source(album("2"));
    assert_eq!(e.q.repeat, Repeat::Off);
}

#[test]
fn regression_pause_invalidates_pending_source() {
    let (tx, _rx) = mpsc::channel();
    let player = Player {
        tx: tx.into(),
        source_request: Default::default(),
        shared: Default::default(),
        likes: Default::default(),
        dislikes: Default::default(),
        eq: Default::default(),
    };
    for cmd in [Cmd::Pause, Cmd::PlayPause] {
        let request = player.begin_source_request();
        player.send(cmd);
        assert!(!player.send_for_request(request, Cmd::Resume));
    }
}

#[cfg(all(windows, feature = "asio"))]
#[test]
#[ignore = "requires a free ASIO driver and WASAPI"]
fn switching_during_load_releases_old_output() {
    let driver = std::env::var("YAMUSIC_TEST_ASIO").unwrap();
    let mut e = test_engine(Some(driver));
    e.paused = false;
    e.ensure_audio(Some(44100)).unwrap();
    assert!(matches!(e.audio, Some(Output::Asio(_))));
    e.stop_audio();
    e.change_output(None, true);
    assert!(e.asio_driver.is_none());
    e.ensure_audio(Some(44100)).unwrap();
    assert!(matches!(e.audio, Some(Output::System { .. })));
}

#[cfg(all(windows, feature = "asio"))]
#[test]
#[ignore = "requires a free ASIO driver and WASAPI"]
fn failed_restore_keeps_previous_driver() {
    let driver = std::env::var("YAMUSIC_TEST_ASIO").unwrap();
    let mut e = test_engine(Some(driver.clone()));
    e.paused = false;
    e.ensure_audio(Some(44100)).unwrap();
    assert!(matches!(e.audio, Some(Output::Asio(_))));
    e.loaded = true;
    e.held_pos = Some(3.5);
    e.current_buf = Some(Buf::from_bytes(b"bad audio"));
    e.change_output(None, true);
    assert!(e.paused && e.sh().audio_output_error.is_some());
    assert_eq!(e.pos(), 3.5);
    assert_eq!(e.asio_driver, Some(driver));
}

#[test]
fn station_switch_does_not_remember_the_previous_track() {
    let mut e = queue_engine();
    e.set_source(Source::Seed { station: "artist:123".into(), header: String::new(), title: String::new() });
    let mut t = wave_batch(&["artist_song"]).tracks.pop().unwrap();
    t.batch_id = "artist batch".into();
    e.q.current = Some(t);
    e.start_wave(Source::Wave, false);
    e.wave.played_station = crate::api::WAVE.into();
    e.wave.remember_wave(&e.q.source, "", e.q.current.as_ref().unwrap(), &e.bg);
    assert!(e.wave.recent.is_empty());
    let mut batch = wave_batch(&["personal_song"]);
    batch.tracks[0].batch_id = "personal batch".into();
    e.on_batch(batch, true);
    e.wave.remember_wave(&e.q.source, "", e.q.current.as_ref().unwrap(), &e.bg);
    assert_eq!(e.wave.recent, ["personal_song"]);
}

#[test]
fn logout_hides_ready_state_before_the_audio_thread_releases_the_device() {
    let (tx, rx) = mpsc::channel();
    let mut e = Engine::new(tx.clone(), Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let p = Player { tx: tx.into(), source_request: Default::default(), shared: e.shared.clone(),
        likes: e.likes.clone(), dislikes: e.dislikes.clone(), eq: e.eq.clone() };
    e.sh().status = Status::Ready;
    e.sh().uid = "old".into();
    p.send(Cmd::Logout);
    assert!(matches!(p.state().status, Status::LoggedOut));
    assert!(p.state().uid.is_empty());
    e.handle(rx.try_recv().unwrap());
    assert!(matches!(p.state().status, Status::LoggedOut));
    e.sh().status = Status::Ready;
    e.sh().uid = "new".into();
    assert_eq!(p.state().uid, "new");
}

#[test]
fn trailer_completion_preserves_new_source_request() {
    use crate::player::trailer::Tick;
    let (tx, rx) = mpsc::channel();
    let mut e = Engine::new(tx.clone(), Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let p = Player { tx: tx.into(), source_request: Default::default(), shared: e.shared.clone(),
        likes: e.likes.clone(), dislikes: e.dislikes.clone(), eq: e.eq.clone() };
    let request = p.begin_source_request();
    let current = p.state();
    e.paused = false;
    p.trailer_tick(&current, Tick::Done { pause: true });
    e.handle(rx.try_recv().unwrap());
    assert!(e.paused && p.is_current_request(request));
    e.gen += 1;
    e.paused = false;
    for tick in [Tick::Done { pause: true }, Tick::Next, Tick::Seek(3.0)] {
        p.trailer_tick(&current, tick);
        e.handle(rx.try_recv().unwrap());
        assert!(!e.paused && p.is_current_request(request));
    }
}

#[test]
fn renewed_token_ignores_audio_from_old_credentials() {
    for old_first in [false, true] {
        let mut e = queue_engine();
        e.uid = "A".into();
        e.sh().status = Status::Ready;
        e.set_source(Source::List { kind: crate::player::ListKind::Album, id: "1".into(), title: String::new() });
        e.q.current = wave_batch(&["1"]).tracks.pop();
        e.paused = true;
        let gen = e.gen;
        let stale_error = Msg::Audio { gen, request: e.download_request, res: Err("нет доступа (HTTP 401 Unauthorized)".into()) };
        let audio = |name: &str| {
            let buf = Buf::from_bytes(include_bytes!("../../../tests/fixtures/silence.mp3"));
            let decoder = Decoded::open(buf.reader()).unwrap();
            (buf, decoder, name.to_owned())
        };
        let stale_ok = Msg::Audio { gen, request: e.download_request, res: Ok(audio("old")) };
        e.update_api(Api::local_server("http://127.0.0.1:0".into()));
        let fresh = Msg::Audio { gen, request: e.download_request, res: Ok(audio("new")) };
        if old_first {
            e.handle(stale_error);
            e.handle(stale_ok);
            assert!(!e.loaded);
            e.handle(fresh);
        } else {
            e.handle(fresh);
            e.handle(stale_error);
            e.handle(stale_ok);
        }
        assert_eq!(e.sh().status, Status::Ready);
        assert_eq!(e.sh().format, "new");
        assert_eq!(e.gen, gen);
    }
}

#[test]
fn token_renewal_keeps_listen_and_shows_retry() {
    let mut e = queue_engine();
    e.uid = "A".into();
    e.q.current = wave_batch(&["first"]).tracks.pop();
    e.start_current();
    assert!(e.wave.listen.is_some());
    e.on_load_error("нет доступа (HTTP 401 Unauthorized)".into());
    e.update_api(Api::local_server("http://127.0.0.1:0".into()));
    assert!(e.wave.listen.is_some());
    assert!(e.sh().loading);
}

#[test]
fn renewal_retries_the_same_tuned_wave() {
    let mut e = queue_engine();
    let seeds = vec!["settingMoodEnergy:fun".to_string()];
    e.wave.tune = Some(seeds.clone());
    for _ in 0..2 {
        let (request, _, _) = e.wave.next_batch_request(crate::api::WAVE, "", true, &[], None);
        assert!(matches!(request, crate::api::WaveSession::Tuned(s) if s == seeds));
    }
    e.on_batch(wave_batch(&["1"]), true);
    assert!(e.wave.tune.is_none());
}

#[test]
fn login_while_logout_is_pending_never_exposes_old_track() {
    let e = queue_engine();
    let p = Player { tx: e.tx.clone(), source_request: Default::default(), shared: e.shared.clone(),
        likes: e.likes.clone(), dislikes: e.dislikes.clone(), eq: e.eq.clone() };
    e.sh().uid = "A".into();
    e.sh().track = wave_batch(&["old"]).tracks.pop();
    e.sh().playing = true;
    p.send(Cmd::Logout);
    p.send(Cmd::Login("B".into()));
    let snapshot = p.state();
    assert!(snapshot.uid.is_empty() && snapshot.track.is_none() && !snapshot.playing);
}

#[test]
fn token_refresh_preserves_pending_remote_track() {
    let mut e = queue_engine();
    let (session, _updates, _events) = crate::api::ynison::Session::channel();
    e.ynison.session = Some(session);
    e.ynison.remote_pending = true;
    e.paused = true;
    e.set_source(Source::List { kind: crate::player::ListKind::Album, id: "1".into(), title: String::new() });
    e.update_api(Api::local_server("http://127.0.0.1:0".into()));
    e.handle(Msg::Remote { request: e.ynison.remote_request, paused: true, res: Ok(Some(Resume {
        source: e.q.source.clone(), tracks: wave_batch(&["new"]).tracks, index: 0, position: 3.0,
        repeat: Repeat::Off, order: None,
    })) });
    assert!(!e.ynison.remote_pending);
    assert_eq!(e.q.current.as_ref().unwrap().id, "new");
}

#[test]
fn delayed_transfer_cannot_pause_the_next_account() {
    let mut e = queue_engine();
    let old = e.account_generation;
    e.cmd(Cmd::Logout);
    e.uid = "B".into();
    e.paused = false;
    e.handle(Msg::TransferOut { generation: old, res: Ok(()), done: Box::new(|_| panic!("устаревшая передача")) });
    e.handle(Msg::Claimed { generation: old, res: Ok(None), done: Box::new(|_| panic!("устаревший захват")) });
    assert!(!e.paused, "принят ответ старой сессии {old}");
}
