//! Slint-кэш обложек поверх `yamusic_core::data::images::Loader`.

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use yamusic_core::data::images::{Ask, Loader, RgbaImage};

/// Бюджет кэша обложек на телефоне. При Stop/LowMemory кэш сбрасывается целиком.
const BUDGET: usize = 24 << 20;

struct Waiter {
    part: Option<Weak<()>>,
    apply: Box<dyn FnOnce(&Image)>,
}

impl Waiter {
    fn live(&self) -> bool {
        self.part.as_ref().is_none_or(|part| part.strong_count() != 0)
    }
}

struct Entry {
    image: Image,
    bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct Inner {
    cache: HashMap<String, Entry>,
    bytes: usize,
    tick: u64,
    waiting: HashMap<String, Vec<Waiter>>,
}

/// Кэш обложек в UI-потоке с бюджетом по байтам.
#[derive(Clone)]
pub struct Images {
    inner: Rc<RefCell<Inner>>,
    loader: Loader,
}

thread_local! {
    static CURRENT: RefCell<Option<Images>> = const { RefCell::new(None) };
}

impl Images {
    pub fn new() -> Images {
        let loader = Loader::new(|key, img| {
            let _ = slint::invoke_from_event_loop(move || {
                CURRENT.with(|c| {
                    if let Some(images) = c.borrow().as_ref() {
                        images.done(key, img);
                    }
                });
            });
        });
        let images = Images { inner: Default::default(), loader };
        CURRENT.with(|c| *c.borrow_mut() = Some(images.clone()));
        images
    }

    /// `px` — сторона в физических пикселях. Колбэк вызывается сразу, если картинка уже в кэше.
    pub fn get(&self, url: &str, px: u32, f: impl FnOnce(&Image) + 'static) {
        self.request(url, px, None, f)
    }

    pub(crate) fn get_for_part(&self, part: &Rc<()>, url: &str, px: u32, f: impl FnOnce(&Image) + 'static) {
        self.request(url, px, Some(Rc::downgrade(part)), f)
    }

    fn request(&self, url: &str, px: u32, part: Option<Weak<()>>, f: impl FnOnce(&Image) + 'static) {
        let ask = if part.is_some() { Ask::Page } else { Ask::Never };
        if url.trim_start_matches("https://").is_empty() {
            return;
        }
        let key = format!("{url}#{px}");
        let mut inner = self.inner.borrow_mut();
        inner.tick += 1;
        let tick = inner.tick;
        if let Some(e) = inner.cache.get_mut(&key) {
            e.tick = tick;
            let image = e.image.clone();
            drop(inner);
            f(&image);
            return;
        }
        let first = !inner.waiting.contains_key(&key);
        inner.waiting.entry(key.clone()).or_default().push(Waiter { part, apply: Box::new(f) });
        drop(inner);
        if !first {
            self.loader.promote(&key, ask);
            return;
        }
        if let Some(old) = self.loader.enqueue(key, px, ask) {
            self.forget(&old);
        }
    }

    fn forget(&self, key: &str) {
        let waiters = self.inner.borrow_mut().waiting.remove(key);
        drop(waiters);
    }

    /// Освободить модели выгруженных строк. Один URL может быть нужен сразу нескольким частям.
    pub(crate) fn prune(&self) {
        let mut inner = self.inner.borrow_mut();
        for waiters in inner.waiting.values_mut() {
            waiters.retain(Waiter::live);
        }
        let keep = inner.waiting.iter().filter(|(_, list)| !list.is_empty()).map(|(key, _)| key.as_str()).collect();
        let dropped = self.loader.cancel_pending_except(&keep);
        // Для уже запущенных запросов сохраняем запись до done, чтобы не запускать их дважды.
        for key in dropped {
            inner.waiting.remove(&key);
        }
    }

    pub fn clear(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.cache.clear();
        inner.bytes = 0;
    }

    fn evict(inner: &mut Inner, limit: usize) {
        while inner.bytes > limit && inner.cache.len() > 1 {
            let Some(oldest) = inner.cache.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else { break };
            if let Some(e) = inner.cache.remove(&oldest) {
                inner.bytes = inner.bytes.saturating_sub(e.bytes);
            }
        }
    }

    fn done(&self, key: String, img: Option<RgbaImage>) {
        let mut inner = self.inner.borrow_mut();
        let waiters = inner.waiting.remove(&key).unwrap_or_default();
        let Some(img) = img else { return };
        let bytes = img.pixels.len();
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&img.pixels, img.width, img.height);
        let image = Image::from_rgba8(buf);
        inner.tick += 1;
        let tick = inner.tick;
        inner.bytes += bytes;
        inner.cache.insert(key, Entry { image: image.clone(), bytes, tick });
        Self::evict(&mut inner, BUDGET);
        drop(inner);
        for w in waiters.into_iter().filter(Waiter::live) {
            (w.apply)(&image);
        }
    }
}
