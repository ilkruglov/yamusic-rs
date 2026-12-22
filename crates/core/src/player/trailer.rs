//! Трейлер: треки звучат отрывками по 12,5 с с первой трети, после последнего — пауза.

use super::Shared;
use std::time::{Duration, Instant};

/// Длина отрывка в секундах.
pub const PART: f32 = 12.5;

/// Что сделать с плеером после шага трейлера.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tick {
    Wait,
    /// Перемотать на начало отрывка.
    Seek(f32),
    Next,
    /// Трейлер окончен; `pause` — поставить плеер на паузу.
    Done { pause: bool },
}

/// Ход трейлера по списку треков.
pub struct Trailer {
    ids: Vec<String>,
    // Номер в трейлере и поколение запуска. Та же песня могла играть ещё до PlayList.
    seeked: Option<(usize, u64)>,
    start: f32,
    seek_at: Option<Instant>,
    done: bool,
    // Пока плеер не переключился на трейлер, чужой трек — не повод его сбрасывать.
    began: bool,
}

impl Trailer {
    pub fn new(ids: Vec<String>) -> Self {
        Self { ids, seeked: None, start: 0.0, seek_at: None, done: false, began: false }
    }

    /// Сделать шаг по состоянию плеера, в котором звучит трек `track`.
    pub fn tick(&mut self, track: &str, s: &Shared, now: Instant) -> Tick {
        let Some(at) = self.ids.iter().position(|id| id == track) else {
            return if self.began { Tick::Done { pause: false } } else { Tick::Wait };
        };
        self.began = true;
        // Позиция пошла — аудио загружено, перемотка дойдёт до плеера.
        if s.loading || s.duration <= 0.0 || s.position <= 0.0 {
            return Tick::Wait;
        }
        let current = (at, s.track_generation);
        if self.seeked != Some(current) {
            let from = (s.duration * 0.33).min((s.duration - PART - 1.0).max(0.0));
            self.seeked = Some(current);
            self.done = false;
            self.start = from;
            self.seek_at = Some(now);
            return Tick::Seek(from);
        }
        if self.done { return Tick::Wait; }
        if s.position + 3.0 < self.start {
            // Перемотка не сработала или ещё не дошла — считаем от фактической позиции.
            if self.seek_at.is_some_and(|at| now.duration_since(at) > Duration::from_millis(1500)) {
                self.start = s.position;
            }
            return Tick::Wait;
        }
        if s.position < self.start + PART {
            return Tick::Wait;
        }
        self.done = true;
        if at + 1 >= self.ids.len() {
            Tick::Done { pause: s.playing }
        } else {
            Tick::Next
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trailer() -> Trailer {
        Trailer::new(vec!["1".into(), "2".into()])
    }

    fn at(position: f32) -> Shared {
        Shared { position, duration: 200.0, playing: true, ..Default::default() }
    }

    #[test]
    fn waits_for_own_track_before_start() {
        let mut t = trailer();
        assert_eq!(t.tick("9", &at(5.0), Instant::now()), Tick::Wait);
    }

    #[test]
    fn foreign_track_after_start_ends_without_pause() {
        let mut t = trailer();
        let now = Instant::now();
        t.tick("1", &Shared::default(), now);
        assert_eq!(t.tick("9", &at(5.0), now), Tick::Done { pause: false });
    }

    #[test]
    fn waits_until_audio_loaded() {
        let mut t = trailer();
        let loading = Shared { loading: true, ..at(1.0) };
        assert_eq!(t.tick("1", &loading, Instant::now()), Tick::Wait);
        assert_eq!(t.tick("1", &at(0.0), Instant::now()), Tick::Wait);
    }

    fn seek(t: &mut Trailer, track: &str, s: &Shared, now: Instant) -> f32 {
        match t.tick(track, s, now) {
            Tick::Seek(from) => from,
            other => panic!("ждали перемотку, а пришло {other:?}"),
        }
    }

    #[test]
    fn same_song_in_new_generation_needs_its_own_seek() {
        let mut t = trailer();
        let now = Instant::now();
        // Снимок до обработки PlayList. Движок отбросит эту перемотку как устаревшую.
        let previous = Shared { track_generation: 7, ..at(32.0) };
        let _ = t.tick("1", &previous, now);
        let current = Shared { track_generation: 8, ..at(0.1) };
        assert_eq!(t.tick("1", &current, now), Tick::Seek(66.0));
        assert_eq!(t.tick("1", &current, now), Tick::Wait);
    }

    #[test]
    fn seeks_to_first_third() {
        let mut t = trailer();
        assert!((seek(&mut t, "1", &at(0.5), Instant::now()) - 66.0).abs() < 1e-3);
    }

    #[test]
    fn short_track_seek_leaves_room_for_part() {
        let mut t = trailer();
        let short = Shared { duration: 20.0, ..at(0.5) };
        assert_eq!(t.tick("1", &short, Instant::now()), Tick::Seek(6.5));
        let tiny = Shared { duration: 10.0, ..at(0.5) };
        assert_eq!(t.tick("2", &tiny, Instant::now()), Tick::Seek(0.0));
    }

    #[test]
    fn next_after_part() {
        let mut t = trailer();
        let now = Instant::now();
        let from = seek(&mut t, "1", &at(0.5), now);
        assert_eq!(t.tick("1", &at(from + 4.0), now), Tick::Wait);
        assert_eq!(t.tick("1", &at(from + PART), now), Tick::Next);
        assert_eq!(t.tick("1", &at(80.0), now), Tick::Wait);
    }

    #[test]
    fn last_track_pauses_only_when_playing() {
        let now = Instant::now();
        for playing in [true, false] {
            let mut t = trailer();
            let from = seek(&mut t, "2", &at(0.5), now);
            let end = Shared { playing, ..at(from + PART) };
            assert_eq!(t.tick("2", &end, now), Tick::Done { pause: playing });
        }
    }

    #[test]
    fn failed_seek_counts_from_real_position() {
        let mut t = trailer();
        let now = Instant::now();
        t.tick("1", &at(0.5), now);
        assert_eq!(t.tick("1", &at(1.0), now + Duration::from_millis(500)), Tick::Wait);
        let later = now + Duration::from_secs(2);
        assert_eq!(t.tick("1", &at(2.0), later), Tick::Wait);
        assert_eq!(t.tick("1", &at(2.0 + PART), later), Tick::Next);
    }
}
