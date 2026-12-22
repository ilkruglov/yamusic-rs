//! Место в выпусках подкастов и главах книг, как `ContinuePlayingPlugin` оригинала.

use std::time::{Duration, Instant};

use crate::api::Track;
use crate::config::log;

use super::Engine;

/// Пока выпуск играет, место уходит на сервер раз в 30 с.
pub(super) const PROGRESS_EVERY: Duration = Duration::from_secs(30);

impl Engine {
    /// Запрос с местом в текущем выпуске; `finished` — дослушан до конца.
    pub(super) fn progress_job(&mut self, finished: bool) -> Option<impl FnOnce() + Send + 'static> {
        self.progress_at = Instant::now();
        let t = self.q.current.as_ref().filter(|t| t.remember_position && self.loaded)?;
        let len = t.duration_ms / 1000;
        let pos = if finished { len } else { (self.pos() as u64).min(len) };
        if len == 0 || pos == 0 {
            return None;
        }
        // Дослушанный выпуск в этот запуск начинается заново.
        self.progress.insert(t.id.clone(), if finished { 0.0 } else { pos as f32 });
        let (api, id) = (self.api.clone()?, t.id.clone());
        Some(move || {
            if let Err(e) = api.progress_sync(&id, pos, len) {
                log(format!("streams/progress: {e}"));
            }
        })
    }

    pub(super) fn save_progress(&mut self, finished: bool) {
        if let Some(job) = self.progress_job(finished) {
            let _ = self.bg.send(Box::new(job));
        }
    }

    /// С какого места начать выпуск: записанное за этот запуск или пришедшее с сервера.
    pub(super) fn progress_of(&self, t: &Track) -> Option<f32> {
        let len = t.duration_ms as f32 / 1000.0;
        let at = if t.remember_position { self.progress.get(&t.id).copied().or(t.stream_progress) } else { None };
        at.filter(|&p| p > 1.0 && p < len - 1.0)
    }
}
