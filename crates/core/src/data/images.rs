//! Фоновая загрузка и декодирование обложек в RGBA без привязки к UI-фреймворку.
//! Последний запрос обслуживается первым — при прокрутке видимые обложки приходят раньше.

use crate::config::log;
use reqwest::blocking::Client;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const WORKERS: usize = 4;
/// Сколько запросов `Ask::Shown` ждёт в очереди: при быстрой прокрутке старые снимаются.
const QUEUED: usize = 128;

/// Декодированное изображение в RGBA8.
pub struct RgbaImage {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Когда запрос можно снять с очереди.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ask {
    Never,
    /// При уходе со страницы.
    Page,
    /// И при прокрутке: строка спросит обложку снова, когда вернётся на экран.
    Shown,
}

/// (ключ `url#px`, размер, когда снимать)
type Queue = Arc<(Mutex<Vec<(String, u32, Ask)>>, Condvar)>;
type OnDone = Arc<dyn Fn(String, Option<RgbaImage>) + Send + Sync>;

/// Декодировать картинку и уменьшить так, чтобы большая сторона не превышала `px`.
pub fn decode(bytes: &[u8], px: u32) -> Option<RgbaImage> {
    let mut img = image::load_from_memory(bytes).ok()?.to_rgba8();
    if img.width() > px || img.height() > px {
        let (w, h) = if img.width() >= img.height() {
            (px, (px as u64 * img.height() as u64 / img.width() as u64).max(1) as u32)
        } else {
            ((px as u64 * img.width() as u64 / img.height() as u64).max(1) as u32, px)
        };
        img = image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle);
    }
    let (width, height) = (img.width(), img.height());
    Some(RgbaImage { pixels: img.into_raw(), width, height })
}

fn worker(http: Client, queue: Queue, on_done: OnDone) {
    loop {
        let (key, px) = {
            let (lock, cv) = &*queue;
            let mut q = lock.lock().unwrap();
            while q.is_empty() {
                q = cv.wait(q).unwrap();
            }
            let (key, px, _) = q.pop().unwrap();
            (key, px)
        };
        let src = key.rsplit_once('#').map_or(key.as_str(), |(u, _)| u);
        let img = http
            .get(src)
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.bytes())
            .map_err(|e| log(format!("обложка {key}: {}", crate::config::chain(&e))))
            .ok()
            .and_then(|b| decode(&b, px));
        on_done(key, img);
    }
}

/// Фоновый пул загрузки и декодирования обложек.
#[derive(Clone)]
pub struct Loader {
    queue: Queue,
}

impl Loader {
    /// Запустить пул воркеров; `on_done` вызывается из рабочего потока.
    pub fn new(on_done: impl Fn(String, Option<RgbaImage>) + Send + Sync + 'static) -> Loader {
        let http = Client::builder().timeout(Duration::from_secs(30)).build().expect("http client");
        let queue: Queue = Default::default();
        let on_done: OnDone = Arc::new(on_done);
        for i in 0..WORKERS {
            let (http, queue, on_done) = (http.clone(), queue.clone(), on_done.clone());
            std::thread::Builder::new()
                .name(format!("img{i}"))
                .spawn(move || worker(http, queue, on_done))
                .expect("img thread");
        }
        Loader { queue }
    }

    /// Поставить запрос в очередь; возвращает снятый ключ `Ask::Shown`, если очередь переполнена.
    pub fn enqueue(&self, key: String, px: u32, ask: Ask) -> Option<String> {
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap();
        q.push((key, px, ask));
        let full = q.iter().filter(|e| e.2 == Ask::Shown).count() > QUEUED;
        let old = if full { q.iter().position(|e| e.2 == Ask::Shown).map(|i| q.remove(i).0) } else { None };
        drop(q);
        cv.notify_one();
        old
    }

    /// Поднять приоритет уже стоящего в очереди запроса.
    pub fn promote(&self, key: &str, ask: Ask) {
        let (lock, _) = &*self.queue;
        let mut q = lock.lock().unwrap();
        if let Some(e) = q.iter_mut().find(|e| e.0 == key) {
            e.2 = e.2.min(ask);
        }
    }

    /// Снять из очереди отменяемые запросы и вернуть их ключи.
    pub fn cancel_pending(&self) -> Vec<String> {
        self.cancel_pending_except(&Default::default())
    }

    /// Оставить запросы, которые ещё нужны видимым частям страницы или плееру.
    pub fn cancel_pending_except(&self, keep: &std::collections::HashSet<&str>) -> Vec<String> {
        let (lock, _) = &*self.queue;
        let mut dropped = Vec::new();
        lock.lock().unwrap().retain(|(key, _, ask)| {
            if *ask == Ask::Never || keep.contains(key.as_str()) {
                return true;
            }
            dropped.push(key.clone());
            false
        });
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_only_discarded_parts_keeps_visible_and_permanent_covers() {
        let loader = Loader { queue: Default::default() };
        loader.enqueue("player".into(), 32, Ask::Never);
        loader.enqueue("shared".into(), 32, Ask::Page);
        for i in 0..256 {
            loader.enqueue(format!("old-{i}"), 32, Ask::Page);
        }
        let dropped = loader.cancel_pending_except(&["shared"].into());
        assert_eq!(dropped.len(), 256);
        let queue = loader.queue.0.lock().unwrap();
        assert_eq!(queue.iter().map(|entry| entry.0.as_str()).collect::<Vec<_>>(), ["player", "shared"]);
    }
}
