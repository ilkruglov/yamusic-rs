//! Slint-обёртка шрифтов и SVG-спрайта поверх `yamusic_core::data::assets`.

use yamusic_core::data::assets::{woff_to_sfnt, Source, FONTS};
use yamusic_core::config::log;
use std::cell::OnceCell;
use std::collections::HashMap;

pub(crate) fn load_fonts(src: &mut Source, pending: &mut Vec<&str>) -> Vec<Vec<u8>> {
    let mut ready = Vec::new();
    pending.retain(|name| {
        if let Some(font) = src.read(&format!("app/fonts/{name}.woff")).and_then(|w| woff_to_sfnt(&w)) {
            ready.push(font);
            false
        } else {
            log(format!("шрифт {name} не найден"));
            true
        }
    });
    ready
}

/// Счётчики меняются при каждом новом начертании, чтобы Slint обновлял и уже видимый текст.
pub(crate) fn font_families(pending: &[&str]) -> (i32, i32) {
    let ready = |prefix: &str| FONTS.iter().filter(|name| name.starts_with(prefix) && !pending.contains(name)).count() as i32;
    (ready("YSText-"), ready("YSMusic-Headline"))
}

#[test]
fn partial_fonts_enable_only_available_families() {
    assert_eq!(font_families(FONTS), (0, 0));
    assert_eq!(font_families(&["YSText-Light"]), (5, 1));
    assert_eq!(font_families(&["YSMusic-HeadlineBold"]), (6, 0));
    let text: Vec<_> = FONTS.iter().copied().filter(|name| name.starts_with("YSText-")).collect();
    assert_eq!(font_families(&text), (0, 1));
}

#[test]
fn late_regular_changes_text_font_state() {
    let mut pending: Vec<_> = FONTS.iter().copied().filter(|&name| name != "YSText-Light").collect();
    let light = font_families(&pending);
    pending.retain(|&name| name != "YSText-Regular");
    let regular = font_families(&pending);
    assert_ne!(light.0, regular.0);
    assert_eq!(light.1, regular.1);
}

pub(crate) fn register_fonts(fonts: Vec<Vec<u8>>) {
    use slint::fontique_012::fontique;
    let mut collection = slint::fontique_012::shared_collection();
    for sfnt in fonts {
        collection.register_fonts(fontique::Blob::new(std::sync::Arc::new(sfnt)), None);
    }
}

/// Спрайт с рендерингом символов в `slint::Image`.
pub struct Sprite {
    main: yamusic_core::data::assets::Sprite,
    /// Спрайт веб-версии для иконок, которых нет в установленной версии приложения (#273).
    web: OnceCell<Option<yamusic_core::data::assets::Sprite>>,
}

impl Sprite {
    pub fn load(src: &mut Source) -> Option<Sprite> {
        let web = OnceCell::new();
        if matches!(src, Source::Web(_)) {
            let _ = web.set(None);
        }
        Some(Sprite { main: yamusic_core::data::assets::Sprite::load(src)?, web })
    }

    pub fn image(&self, id: &str, vars: &HashMap<&str, &str>) -> slint::Image {
        self.main
            .svg(id, vars)
            .or_else(|| {
                let web = self.web.get_or_init(|| yamusic_core::data::assets::Sprite::load(&mut Source::web()));
                web.as_ref()?.svg(id, vars)
            })
            .and_then(|s| slint::Image::load_from_svg_data(s.as_bytes()).ok())
            .unwrap_or_else(|| {
                log(format!("иконка {id} не найдена"));
                slint::Image::default()
            })
    }
}
