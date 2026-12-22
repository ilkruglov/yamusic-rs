//! Страницы интерфейса десктопа.

pub(super) mod artist;
pub(super) mod collection;
pub(super) mod history;
pub(super) mod landing;
pub(super) mod list;
pub(super) mod search;
pub(super) mod wave;

use super::App;

/// Привязать колбэки всех страниц.
pub(super) fn bind(app: &App) {
    wave::bind(app);
    collection::bind(app);
    list::bind(app);
    artist::bind(app);
    search::bind(app);
    landing::register(app);
    history::register(app);
}
