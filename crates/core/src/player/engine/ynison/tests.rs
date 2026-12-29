use super::*;
use crate::api::Track;
use crate::audio::{decode::Decoded, output::Output, stream::Buf};
use rodio::{buffer::SamplesBuffer, Sink};
use crate::player::{After, Cmd, ListKind, Repeat, Source};
use std::sync::Arc;
use std::time::Duration;

fn engine() -> Engine {
    Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default())
}

fn track(id: u32) -> Track {
    crate::api::parse_track(&serde_json::json!({"id":id, "title":"t", "durationMs":120000})).unwrap()
}

fn source() -> Source {
    Source::List { kind: ListKind::Album, id: "5".into(), title: String::new() }
}

#[test]
fn next_track_does_not_inherit_the_finished_sinks_position() {
    // Дочитываем 1:41 без звуковой карты и без ожидания в реальном времени.
    let (sink, mut audio) = Sink::new_idle();
    sink.append(SamplesBuffer::new(1, 1000, vec![0.0_f32; 101_000]));
    for _ in 0..102_000 {
        if sink.empty() {
            break;
        }
        audio.next();
    }
    assert!(sink.empty());
    assert!(sink.get_pos() >= Duration::from_secs(100));

    let mut e = engine();
    e.sink = Some(sink);
    let (out, mut mixer) = Output::for_test();
    let mut output = super::super::Output::Test(out);
    let samples = SamplesBuffer::new(2, 44100, vec![0.5_f32; 2 * 44100 * 9]);
    e.sink = Some(output.track_sink(samples, 1.0).unwrap());
    e.audio = Some(output);
    e.sink().unwrap().play();
    let (session, updates, _events) = Session::channel();
    e.ynison.session = Some(session);
    e.q.current = Some(track(2));
    e.loaded = true;
    e.paused = false;
    e.publish_start();
    let (_, Update::Queue(now)) = updates.try_recv().unwrap() else { panic!() };
    assert_eq!(now.playback.progress_ms, 0);

    // Очередь микшера может начинаться с тишины. Считаем восемь секунд самого трека.
    assert!(mixer.by_ref().take(44100).any(|sample| sample != 0.0));
    for _ in 1..(2 * 44100 * 8) {
        mixer.next();
    }
    e.cmd(Cmd::PlayPause);
    let (_, Update::Status(status)) = updates.try_recv().unwrap() else { panic!() };
    assert!(status.paused);
    assert!(status.progress_ms.abs_diff(8_000) <= 10, "position {} ms", status.progress_ms);
}

#[test]
fn transition_publishes_one_consistent_snapshot_before_the_mixer_reads() {
    use crate::player::PrefetchKey;

    #[derive(Debug, PartialEq)]
    enum Mode { Auto, Prefetch, Next, Crossfade, Repeat }

    for mode in [Mode::Auto, Mode::Prefetch, Mode::Next, Mode::Crossfade, Mode::Repeat] {
        let mut e = engine();
        let (mut old, mut new) = (track(1), track(2));
        old.duration_ms = 110_540;
        new.duration_ms = 140_300;
        new.title = "Второй трек".into();
        e.cmd(Cmd::PlayList { source: source(), tracks: vec![old, new], start: 0, after: After::Loop });
        let (session, updates, _events) = Session::channel();
        e.ynison.session = Some(session);
        let (out, _mixer) = Output::for_test();
        let (sink, mut samples) = Sink::new_idle();
        sink.append(SamplesBuffer::new(1, 1000, vec![0.0_f32; 110_544]));
        let fade = mode == Mode::Crossfade;
        for _ in 0..if fade { 109_000 } else { 111_000 } {
            if sink.empty() {
                break;
            }
            samples.next();
        }
        assert_eq!(sink.empty(), !fade);
        e.audio = Some(super::super::Output::Test(out));
        e.sink = Some(sink);
        e.loaded = true;
        e.paused = false;
        assert!(e.pos() > 108.0);
        let buf = Buf::from_bytes(include_bytes!("../../../../tests/fixtures/silence.mp3"));
        let audio = || (buf.clone(), Decoded::open(buf.reader()).unwrap(), "MP3".into());
        e.current_buf = Some(buf.clone());
        if mode != Mode::Auto {
            e.prefetch = Some((PrefetchKey::current("2"), audio()));
        }
        match mode {
            Mode::Auto => {
                e.tick();
                assert!(updates.try_recv().is_err());
                e.handle(Msg::Audio { gen: e.gen, request: e.download_request, res: Ok(audio()) });
            }
            Mode::Next => e.cmd(Cmd::Next),
            Mode::Crossfade => {
                e.crossfade = Duration::from_secs(2);
                assert!(e.crossfade_due());
                e.tick();
                assert!(e.fading.is_some());
            }
            Mode::Repeat => {
                e.q.repeat = Repeat::One;
                e.tick();
                let (_, Update::Status(status)) = updates.try_recv().unwrap() else { panic!() };
                assert_eq!(status.progress_ms, 0);
                assert_eq!(status.duration_ms, 110_540);
                assert_eq!(e.q.current.as_ref().unwrap().id, "1");
                continue;
            }
            Mode::Prefetch => e.tick(),
        }
        let (_, Update::Queue(now)) = updates.try_recv().unwrap() else { panic!("{mode:?}") };
        assert_eq!(now.index, 1, "{mode:?}");
        assert_eq!(now.tracks[now.index].id, "2", "{mode:?}");
        assert_eq!(now.tracks[now.index].title, "Второй трек");
        assert_eq!(now.playback.duration_ms, 140_300, "{mode:?}");
        assert_eq!(now.playback.progress_ms, 0, "{mode:?}");
        assert!(!now.playback.paused);
        assert!(updates.try_recv().is_err());
    }
}

#[test]
fn restored_position_survives_starting_the_next_source() {
    let mut e = engine();
    e.cmd(Cmd::PlayList { source: source(), tracks: vec![track(1), track(2)], start: 0, after: After::Loop });
    e.cmd(Cmd::Next);
    e.resume_at = Some(("2".into(), 1.5));
    let (session, updates, _events) = Session::channel();
    e.ynison.session = Some(session);
    let buf = Buf::from_bytes(&include_bytes!("../../../../tests/fixtures/silence.mp3").repeat(100));
    let src = Decoded::open(buf.reader()).unwrap();
    e.play_loaded((buf, src, "MP3".into()));
    assert!(e.audio.is_none());
    let (_, Update::Queue(now)) = updates.try_recv().unwrap() else { panic!() };
    assert_eq!(now.index, 1);
    assert_eq!(now.tracks[now.index].id, "2");
    assert!(now.playback.paused);
    assert_eq!(now.playback.progress_ms, 1500);
}

#[test]
fn restored_track_does_not_claim_session_until_played() {
    let mut e = engine();
    e.api = Some(crate::api::Api::new(""));
    e.q.current = Some(track(1));
    e.loaded = true;
    e.held_pos = Some(35.0);
    e.publish_start();
    e.cmd(Cmd::Repeat(Repeat::One));
    e.cmd(Cmd::Volume(0.9));
    assert!(e.ynison.session.is_none());
    let (done, rx) = mpsc::channel();
    e.leave(done);
    rx.recv_timeout(Duration::from_secs(1)).unwrap();
}

#[test]
fn playlist_snapshot_keeps_duplicates_and_actual_order_after_jump_and_enqueue() {
    let mut e = engine();
    e.cmd(Cmd::PlayList { source: source(), tracks: vec![track(7), track(8), track(7), track(9)], start: 0, after: After::Loop });
    e.cmd(Cmd::Jump(1));
    e.cmd(Cmd::Enqueue { tracks: vec![track(10)], next: true });
    let now = e.ynison_now().unwrap();
    assert_eq!(now.index, 2);
    assert_eq!(now.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["7", "8", "7", "10", "9"]);
    e.cmd(Cmd::Shuffle(true));
    let now = e.ynison_now().unwrap();
    let order = now.shuffle_indices.unwrap();
    assert_eq!(order[2], now.index);
    let next: Vec<_> = order[3..].iter().map(|&i| &now.tracks[i].id).collect();
    assert_eq!(next, e.q.queue.iter().map(|t| &t.id).collect::<Vec<_>>());
    e.cmd(Cmd::Shuffle(false));
    assert_eq!(e.q.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["10", "9"]);
}

#[test]
fn phone_volume_is_reported_without_attenuating_audio_twice() {
    let mut e = engine();
    e.cmd(Cmd::Volume(1.0));
    e.cmd(Cmd::SystemVolume(4, 15));
    e.ynison.reset();
    assert_eq!(e.ynison.system_volume, Some(4.0 / 15.0));
    let (session, updates, _events) = Session::channel();
    e.ynison.session = Some(session);
    e.cmd(Cmd::SystemVolume(6, 15));
    e.cmd(Cmd::SystemVolume(9, 15));
    assert!(updates.try_recv().is_err());
    e.ynison.volume_due = Some(Instant::now());
    e.tick_ynison();
    assert!(matches!(updates.try_recv(), Ok((_, Update::Volume(0.6)))));
    assert_eq!(e.gain(), 1.0);
    e.cmd(Cmd::SystemVolume(9, 15));
    e.cmd(Cmd::SystemVolume(1, 0));
    assert!(e.ynison.volume_due.is_none());
    e.cmd(Cmd::SystemVolume(0, 15));
    e.ynison.volume_due = Some(Instant::now());
    e.tick_ynison();
    assert!(matches!(updates.try_recv(), Ok((_, Update::Volume(0.0)))));
}

#[test]
fn status_queue_and_volume_are_sent_separately() {
    let mut e = engine();
    e.cmd(Cmd::PlayList { source: source(), tracks: vec![track(1), track(2)], start: 0, after: After::Loop });
    let (session, updates, _events) = Session::channel();
    e.ynison.session = Some(session);
    e.loaded = true;
    e.paused = false;
    e.held_pos = Some(37.5);
    e.publish_start();
    let (_, Update::Queue(now)) = updates.try_recv().unwrap() else { panic!() };
    assert!(!now.playback.paused);
    assert_eq!(now.playback.progress_ms, 37_500);
    e.cmd(Cmd::PlayPause);
    assert!(matches!(updates.try_recv(), Ok((_, Update::Status(Playback { paused: true, .. })))));
    e.cmd(Cmd::Seek(19.0));
    e.cmd(Cmd::Prev);
    e.cmd(Cmd::Volume(2.0));
    assert!(updates.try_recv().is_err());
    e.ynison.seek_due = Some(Instant::now());
    e.ynison.volume_due = Some(Instant::now());
    e.tick();
    assert!(matches!(updates.try_recv(), Ok((_, Update::Status(Playback { progress_ms: 0, .. })))));
    assert!(matches!(updates.try_recv(), Ok((_, Update::Volume(1.0)))));
    e.cmd(Cmd::Repeat(Repeat::All));
    e.cmd(Cmd::Enqueue { tracks: vec![track(3)], next: false });
    e.cmd(Cmd::Shuffle(true));
    for _ in 0..3 {
        assert!(matches!(updates.try_recv(), Ok((_, Update::Queue(Now { repeat: Repeat::All, .. })))));
    }
    e.cmd(Cmd::Seek(12.5));
    e.leave(mpsc::channel().0);
    assert!(matches!(updates.try_recv(), Ok((_, Update::Leave(Some(Playback { paused: true, progress_ms: 12_500, .. }), _)))));
}

#[test]
fn wave_uses_all_recommendations_and_source_seeds() {
    let mut e = engine();
    e.set_source(Source::Seed { station: "artist:5,genre:pop".into(), header: String::new(), title: String::new() });
    e.wave.session = "radio".into();
    e.q.current = Some(track(1));
    e.q.queue.extend((2..32).map(track));
    let now = e.ynison_now().unwrap();
    assert_eq!(now.tracks.len(), 31);
    assert_eq!(now.seeds, ["artist:5", "genre:pop"]);
}

#[test]
fn end_of_queue_sends_pause_before_clearing_track() {
    let mut e = engine();
    let (session, updates, _events) = Session::channel();
    e.ynison.session = Some(session);
    e.q.current = Some(track(1));
    e.loaded = true;
    e.paused = false;
    e.finish_track();
    assert!(e.q.current.is_none());
    assert!(matches!(updates.try_recv(), Ok((_, Update::Status(Playback { progress_ms: 120_000, paused: true, .. })))));
}

#[test]
fn remote_repeat_does_not_reload_or_seek_to_old_status() {
    let mut e = engine();
    e.cmd(Cmd::PlayList { source: source(), tracks: vec![track(1)], start: 0, after: After::Loop });
    let (session, updates, events) = Session::channel();
    e.ynison.session = Some(session);
    e.loaded = true;
    e.paused = false;
    e.held_pos = Some(22.0);
    let playing = Playing {
        entity_type: "ALBUM".into(),
        entity_id: "5".into(),
        track_ids: vec!["1".into()],
        repeat: Repeat::One,
        progress_ms: 100,
        ..Playing::default()
    };
    events.send(Event::Player(playing, Change::Queue)).unwrap();
    e.poll_ynison();
    assert_eq!(e.q.repeat, Repeat::One);
    assert_eq!(e.pos(), 22.0);
    assert!(e.loaded && !e.paused);
    assert!(updates.try_recv().is_err());
}

#[test]
fn remote_pause_and_handoff_do_not_echo_or_write_on_leave() {
    let mut e = engine();
    let (session, updates, events) = Session::channel();
    e.ynison.session = Some(session);
    e.q.current = Some(track(1));
    e.loaded = true;
    e.held_pos = Some(5.0);
    e.paused = false;
    let state = Playing { track_ids: vec!["1".into()], paused: true, progress_ms: 36_500, ..Playing::default() };
    events.send(Event::Player(state, Change::Status)).unwrap();
    events.send(Event::Volume(0.25)).unwrap();
    e.poll_ynison();
    assert!(e.paused);
    assert_eq!(e.pos(), 36.5);
    assert_eq!(e.volume, 0.25);
    e.paused = false;
    events.send(Event::Lost).unwrap();
    e.poll_ynison();
    assert!(e.paused && e.ynison.session.is_none());
    e.leave(mpsc::channel().0);
    assert!(updates.try_recv().is_err());
}

#[test]
fn regression_remote_seek() {
    let mut e = engine();
    e.q.current = Some(track(1));
    e.cmd(Cmd::Seek(25.0));
    let p = Playing {
        entity_type: "ALBUM".into(),
        entity_id: "5".into(),
        track_ids: vec!["1".into()],
        progress_ms: 55000,
        paused: true,
        ..Playing::default()
    };
    e.remote_player(p, Change::Status);
    assert_eq!(e.resume_at.as_ref().unwrap().1, 55.0);
    let buf = Buf::from_bytes(include_bytes!("../../../../tests/fixtures/silence.mp3"));
    let src = Decoded::open(buf.reader()).unwrap();
    e.play_loaded((buf, src, "MP3".into()));
    assert_eq!(e.pos(), 55.0);
}

#[test]
fn queue_edits_keep_the_position_of_the_same_occurrence() {
    let mut e = engine();
    e.cmd(Cmd::PlayList { source: source(), tracks: vec![track(1), track(2), track(1)], start: 0, after: After::Loop });
    e.loaded = true;
    e.held_pos = Some(40.0);
    let now = e.ynison_now().unwrap();
    let mut p = Playing {
        entity_type: "ALBUM".into(), entity_id: "5".into(), track_ids: vec!["1".into(), "2".into(), "1".into()],
        shuffle_indices: Some(vec![0, 2, 1]), progress_ms: 5000, index: 2, ..Playing::default()
    };
    keep_local_status(&now, &mut p);
    assert_eq!(p.progress_ms, 5000);
    p.index = 0;
    keep_local_status(&now, &mut p);
    assert_eq!(p.progress_ms, 40_000);
    assert!(p.paused);
}

#[test]
fn local_changes_during_remote_load_are_published_once() {
    for cmd in [None, Some(Cmd::Pause), Some(Cmd::PlayPause), Some(Cmd::Repeat(Repeat::All))] {
        let mut e = engine();
        e.set_source(source());
        let (session, updates, _events) = Session::channel();
        e.ynison.session = Some(session);
        e.q.current = Some(track(1));
        e.ynison.remote_load = Some((e.gen, false));
        let pause = matches!(cmd, Some(Cmd::Pause | Cmd::PlayPause));
        e.paused = !pause;
        let repeat = matches!(cmd, Some(Cmd::Repeat(_)));
        if let Some(cmd) = cmd {
            e.cmd(cmd);
        }
        assert!(updates.try_recv().is_err());
        let buf = Buf::from_bytes(include_bytes!("../../../../tests/fixtures/silence.mp3"));
        let src = Decoded::open(buf.reader()).unwrap();
        e.play_loaded((buf, src, "MP3".into()));
        if repeat {
            let (_, Update::Queue(now)) = updates.try_recv().unwrap() else { panic!() };
            assert!(now.playback.paused);
            assert_eq!(now.repeat, Repeat::All);
        } else if pause {
            assert!(matches!(updates.try_recv(), Ok((_, Update::Status(Playback { paused: true, .. })))));
        }
        assert!(updates.try_recv().is_err());
    }
}

#[test]
fn remote_retry_keeps_phone_paused_when_restore_fails() {
    let mut e = engine();
    let (session, updates, _events) = Session::channel();
    e.ynison.session = Some(session);
    e.q.current = Some(track(1));
    e.loaded = true;
    e.paused = true;
    e.held_pos = Some(23.0);
    // Без буфера restore_at гарантированно вернёт false даже на машине со звуковой картой.
    for _ in 0..2 {
        e.remote_player(Playing {
            track_ids: vec!["1".into()], progress_ms: 23_000, paused: false, ..Playing::default()
        }, Change::Status);
        assert!(e.paused);
        assert_eq!(e.held_pos, Some(23.0));
        assert!(matches!(updates.try_recv(), Ok((_, Update::Status(Playback { paused: true, progress_ms: 23_000, .. })))),
            "на повторный Play телефон не получил паузу с прежней позицией");
        assert!(updates.try_recv().is_err());
    }
}
