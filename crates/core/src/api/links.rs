//! Ссылки на music.yandex.ru и код плеера для вставки на сайт.

use super::Track;

/// Ссылка на трек, внутри альбома — если он известен.
pub fn track_link(t: &Track) -> String {
    match &t.album_id {
        Some(a) => format!("https://music.yandex.ru/album/{a}/track/{}", t.id),
        None => format!("https://music.yandex.ru/track/{}", t.id),
    }
}

/// Подпись плеера плейлиста: ссылка на него и на владельца. Без имени или логина владельца
/// оригинал оставляет подпись пустой.
pub fn owner_link(link: &str, name: &str, login: &str) -> String {
    if name.is_empty() || login.is_empty() {
        return String::new();
    }
    format!("{link} — <a href=\"https://music.yandex.ru/users/{login}\">{name}</a>")
}

/// Код для вставки плеера на сайт, как в окне «HTML-код» оригинала.
pub fn iframe_code(path: &str, w: u32, h: u32, link: &str) -> String {
    format!(
        "<iframe frameborder=\"0\" allow=\"clipboard-write\" style=\"border:none;width:{w}px;height:{h}px;\" width=\"{w}\" height=\"{h}\" src=\"https://music.yandex.ru/iframe/{path}\">Слушайте {link} на Яндекс Музыке</iframe>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_embed_caption_needs_owner() {
        let link = "<a href=\"https://music.yandex.ru/users/ya/playlists/7\">Лето</a>";
        assert_eq!(
            iframe_code("playlist/ya/7", 614, 556, &owner_link(link, "Яна", "ya")),
            "<iframe frameborder=\"0\" allow=\"clipboard-write\" style=\"border:none;width:614px;height:556px;\" width=\"614\" height=\"556\" src=\"https://music.yandex.ru/iframe/playlist/ya/7\">Слушайте <a href=\"https://music.yandex.ru/users/ya/playlists/7\">Лето</a> — <a href=\"https://music.yandex.ru/users/ya\">Яна</a> на Яндекс Музыке</iframe>"
        );
        // Как у оригинала: без владельца подпись пустая, остаётся только «Слушайте  на Яндекс Музыке».
        assert_eq!(owner_link(link, "", "ya"), "");
        assert_eq!(owner_link(link, "Яна", ""), "");
    }
}
