//! Неофициальный API Яндекс Музыки.

use base64::Engine as _;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::Method;
use serde_json::{json, Value};
use sha2::Sha256;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::client::{token_allowed, ANDROID_CLIENT, API_BASE as BASE, MP3_SALT, SIGN_KEY};

// Теги ID3 старый загрузчик заменял своими. Для сравнения берём весь звук после тега.
pub(crate) fn saved_payload(file: &mut std::fs::File) -> std::io::Result<(u64, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    file.rewind()?;
    let mut head = [0; 10];
    file.read_exact(&mut head)?;
    let start = crate::tags::existing_id3_len(&head) as u64;
    let size = file.metadata()?.len().checked_sub(start).filter(|len| *len > 0)
        .ok_or_else(|| std::io::Error::other("нет аудиоданных"))?;
    file.seek(SeekFrom::Start(start))?;
    Ok((start, size))
}

pub(crate) fn same_saved_files(left: &mut std::fs::File, right: &mut std::fs::File, stop: &std::sync::atomic::AtomicBool) -> std::io::Result<bool> {
    use std::io::Seek;
    right.rewind()?;
    let len = right.metadata()?.len();
    same_saved_audio(left, right, Some(len), None, stop)
}

fn same_saved_audio(local: &mut std::fs::File, remote: impl std::io::Read, length: Option<u64>, checksum: Option<&str>, stop: &std::sync::atomic::AtomicBool) -> std::io::Result<bool> {
    use std::io::{Cursor, Read, Seek, SeekFrom};
    let (start, size) = saved_payload(local)?;
    let mut remote = cancellable_reader(remote, stop);
    let mut head = [0; 10];
    remote.read_exact(&mut head)?;
    let tag = crate::tags::existing_id3_len(&head) as u64;
    if length.is_some_and(|total| total.checked_sub(tag) != Some(size)) { return Ok(false); }
    let mut remote = Cursor::new(head).chain(remote);
    let mut md5 = Md5::new();
    if std::io::copy(&mut remote.by_ref().take(tag), &mut md5)? != tag { return Ok(false); }
    if let Some(hash) = checksum.filter(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit())) {
        // Некоторые CDN используют MD5 всего объекта как сильный ETag.
        std::io::copy(&mut cancellable_reader(&mut *local, stop), &mut md5)?;
        if hash.eq_ignore_ascii_case(&format!("{:x}", md5.finalize())) { return Ok(true); }
        local.seek(SeekFrom::Start(start))?;
    }
    let mut a = [0; 16 * 1024];
    let mut b = [0; 16 * 1024];
    let mut remaining = size;
    loop {
        let n = remote.read(&mut b)?;
        if n == 0 { return Ok(remaining == 0); }
        if n as u64 > remaining { return Ok(false); }
        remaining -= n as u64;
        local.read_exact(&mut a[..n])?;
        if a[..n] != b[..n] { return Ok(false); }
    }
}

#[cfg(test)]
#[test]
fn legacy_audio_matches_after_tag_replacement() {
    use std::io::Write;
    let audio = vec![42; 100_000];
    let mut remote = vec![b'I', b'D', b'3', 3, 0, 0, 0, 0, 0, 5, 1, 2, 3, 4, 5];
    remote.extend(&audio);
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&audio).unwrap();
    let etag = format!("{:x}", Md5::digest(&remote));
    let stop = std::sync::atomic::AtomicBool::new(false);
    assert!(same_saved_audio(&mut file, &remote[..], Some(remote.len() as u64), None, &stop).unwrap());
    assert!(same_saved_audio(&mut file, &remote[..15], Some(remote.len() as u64), Some(&etag), &stop).unwrap());
    remote[20_000] = 17;
    assert!(!same_saved_audio(&mut file, &remote[..], None, None, &stop).unwrap());
}

#[cfg(test)]
#[test]
fn cancellation_stops_legacy_audio_verification_before_network() {
    let api = Api::new("");
    let mut file = tempfile::tempfile().unwrap();
    let error = api.matches_saved_audio("invalid URL", &mut file, &std::sync::atomic::AtomicBool::new(true)).unwrap_err();
    assert_eq!(error.to_string(), STOPPED);
}

/// Проверяем отмену перед каждым чтением файла или ответа CDN.
pub(crate) fn cancellable_reader<'a, R: std::io::Read + 'a>(input: R, stop: &'a std::sync::atomic::AtomicBool) -> impl std::io::Read + 'a {
    struct Reader<'a, R>(R, &'a std::sync::atomic::AtomicBool);
    impl<R: std::io::Read> std::io::Read for Reader<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            check_download(self.1)?;
            self.0.read(buf)
        }
    }
    Reader(input, stop)
}

pub(crate) fn check_download(stop: &std::sync::atomic::AtomicBool) -> std::io::Result<()> {
    if stop.load(std::sync::atomic::Ordering::Relaxed) { Err(std::io::Error::other(STOPPED)) } else { Ok(()) }
}

pub const WAVE: &str = "user:onyourwave";
/// Ошибка `download_to`, когда загрузку остановили.
pub const STOPPED: &str = "остановлено";
/// Срок одного запроса к аудиофайлу. Что не успело скачаться, докачает следующий запрос.
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);

pub type Res<T> = Result<T, String>;

/// Качество звука из настроек: 0 превосходное, 1 оптимальное, 2 экономичное.
pub static QUALITY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Ссылка на картинку Яндекса: `uri` содержит `%%` вместо размера.
pub fn pic(uri: &str, size: u32) -> String {
    let uri = uri.trim_start_matches("https://").trim_start_matches("http://");
    // get-music-misc отдаёт только эти размеры, на остальные — 404.
    let size = if uri.contains("/get-music-misc/") {
        [30, 40, 50, 75, 80, 100, 150, 160, 200, 300, 400, 460, 600, 700, 800, 1000].into_iter().find(|&s| s >= size).unwrap_or(1000)
    } else if uri.contains("/get-music-feed-promotion/") {
        // У промо-картинок («Актуальное» в «Книгах и подкастах») нет 600x600 — 404, карточки
        // оставались пустыми. Оригинал просит их в 400 и 800 для экрана с масштабом
        // (`PromotionsCard`: size 400, srcset 2x).
        if size <= 400 { 400 } else { 800 }
    } else {
        [50, 100, 200, 300, 400, 600, 1000].into_iter().find(|&s| s >= size).unwrap_or(1000)
    };
    format!("https://{}", uri.replace("%%", &format!("{size}x{size}")))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Named {
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
    /// Фото без фона: его ставят над названием трека в «Моей волне».
    pub cutout: Option<String>,
    /// «Сборник» вместо исполнителя.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub various: bool,
    /// Составной исполнитель («A & B») по частям: меню трека открывает их по отдельности.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub decomposed: Vec<Named>,
}

#[derive(Clone, Debug)]
struct PlaylistSlot {
    revision: u64,
    index: usize,
    album: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Track {
    /// Ревизия и серверная позиция строки, выбранной пользователем.
    playlist_slot: Option<Box<PlaylistSlot>>,
    /// Позиция в исходном списке при воспроизведении. У ручной вставки её нет.
    pub(crate) list_position: Option<usize>,
    pub(crate) returned_to_queue: bool,
    pub id: String,
    pub album_id: Option<String>,
    pub title: String,
    /// «Hardtekk», «Remix» — официальное приложение пишет её серым после названия.
    pub version: String,
    pub artists: String,
    pub artist_list: Vec<Named>,
    pub duration_ms: u64,
    pub cover: Option<String>,
    /// Фото без фона, выпущенное к самому релизу (`cutoutCover` трека); есть не у всех.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub cutout: Option<String>,
    pub explicit: bool,
    pub lyrics: bool,
    /// Популярный трек альбома (`bests`): у оригинала молния в строке.
    pub best: bool,
    pub color: Option<[u8; 3]>,
    /// Для тегов скачанного файла: альбом, год, номер трека.
    pub album_title: String,
    pub year: Option<u32>,
    pub position: Option<u32>,
    /// Пакет волны, из которого пришёл трек: с ним уходит фидбек по этому треку.
    pub batch_id: String,
    /// Оттенок и энергия трека: по ним «Моя волна» на телефоне красит фон.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub mood: Option<Mood>,
    /// `type` трека: music, podcast-episode, audiobook, fairy-tale… Пусто — music.
    pub kind: String,
    /// Первый трек тома в альбоме из нескольких томов: номер диска для заголовка «Диск N».
    pub disk: Option<u32>,
    /// День выхода выпуска (`pubDate`) по местному времени, как `new Date(pubDate)` в
    /// `PodcastMeta` оригинала: дата под названием на странице подкаста.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub pub_date: Option<chrono::NaiveDate>,
}

/// `trackParameters` из ответа API.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub struct Mood {
    pub hue: f32,
    pub energy: f32,
}

impl Track {
    /// Тот же трек, но не привязанный к строке показанного плейлиста.
    pub fn detached(mut self) -> Self {
        self.playlist_slot = None;
        self
    }

    /// Выпуск подкаста (`isTrackPodcast` оригинала).
    pub fn is_episode(&self) -> bool {
        self.kind == "podcast-episode"
    }

    /// Глава аудиокниги. Сказку (`fairy-tale`) оригинал считает обычным треком: «О треке».
    pub fn is_chapter(&self) -> bool {
        self.kind == "audiobook"
    }

    /// "trackId:albumId" — такой формат ждут лайки и фидбек волны.
    pub fn full_id(&self) -> String {
        match &self.album_id {
            Some(a) => format!("{}:{}", self.id, a),
            None => self.id.clone(),
        }
    }

    pub fn cover_url(&self, size: u32) -> Option<String> {
        self.cover.as_deref().map(|c| pic(c, size))
    }

    /// Фото над названием в «Моей волне», как у `VibePage` оригинала: только при главном
    /// исполнителе (первом), сначала фото релиза, иначе фото этого исполнителя. Размер `orig`,
    /// как у оригинала (`size: "orig"`): это кадр 5:4 с прозрачными краями, а квадратный
    /// размер сервер обрезает по бокам.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub fn cutout_url(&self) -> Option<String> {
        let main = self.artist_list.first()?;
        let uri = self.cutout.as_deref().or(main.cutout.as_deref())?;
        Some(format!("https://{}", uri.trim_start_matches("https://").replace("%%", "orig")))
    }
}

#[derive(Clone, Debug)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
    pub color: Option<[u8; 3]>,
}

#[derive(Clone, Debug)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub artists: String,
    /// `u32`, как у трека: место под `about` без роста `net::Data` (clippy `large_enum_variant`).
    pub year: Option<u32>,
    pub kind: String,
    pub cover: Option<String>,
    pub likes: u64,
    pub label: String,
    pub label_id: Option<NonZeroU64>,
    pub artist_cover: Option<String>,
    pub artist_list: Vec<Named>,
    /// Вкладка «О подкасте» / «О книге»; у музыки `None`. В коробке, чтобы альбомы в поиске и
    /// коллекции не росли из-за полей немногих альбомов.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub about: Option<Box<AlbumAbout>>,
}

/// Что показывает вкладка «О …» подкаста, книги и сказки (`NonMusicContent` оригинала,
/// `8390-…js`, модуль 98390): описание и строки сведений.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(target_os = "android", allow(dead_code))]
pub struct AlbumAbout {
    /// `description` текстом: в ответе бывают сущности и `<br>`.
    pub description: String,
    /// `contentWarning: explicit` — «Возрастное ограничение: 18+».
    pub explicit: bool,
    /// `durationSec` (у книг) — «Продолжительность».
    pub duration_sec: u64,
    /// Все `labels`: id (у кого есть — ссылка на страницу лейбла) и название.
    pub labels: Vec<(Option<NonZeroU64>, String)>,
}

#[derive(Clone, Debug)]
pub struct Playlist {
    pub uid: String,
    pub kind: String,
    pub title: String,
    pub owner: String,
    pub covers: Vec<String>,
    pub description: String,
    /// "2026-10-11T09:24:09+00:00"
    pub modified: String,
    pub color: Option<[u8; 3]>,
    pub likes: u64,
    /// Логин владельца — им адресуется плейлист в коде для вставки.
    pub login: String,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub track_count: u64,
}

#[derive(Clone, Debug)]
pub struct TopArtist {
    pub artist: Artist,
    pub seconds: u64,
    pub position: u32,
    /// same, up, down, new
    pub progress: String,
}

/// Блоки страницы «Коллекция» — те же источники, что у официального приложения.
#[derive(Clone, Debug, Default)]
pub struct Collection {
    pub likes_count: u64,
    pub likes_cover: Option<String>,
    pub likes_preview: Vec<Track>,
    pub top_artists: Arc<[TopArtist]>,
    pub playlist_tabs: Arc<[(String, Vec<Playlist>)]>,
    pub album_tabs: Arc<[(String, Vec<Album>)]>,
}

/// Вайб на колесе «Моей волны».
#[derive(Clone, Debug)]
pub struct WheelItem {
    pub name: String,
    pub description: String,
    pub cover: Option<String>,
    pub round: bool,
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub control_accent: bool,
    pub seeds: Vec<String>,
    /// Цвет обложки: по его оттенку телефонный клиент красит подложку карточки.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub color: Option<[u8; 3]>,
}

impl WheelItem {
    /// Станция ротора для карточки; None — обычная «Моя волна».
    pub fn station(&self) -> Option<String> {
        let seed = self.seeds.first().filter(|s| s.as_str() != WAVE)?;
        Some(match seed.split_once(':') {
            Some(("artist-tracks", id)) => format!("artist:{id}"),
            _ => seed.clone(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pin {
    pub title: String,
    pub subtitle: String,
    pub cover: Option<String>,
    pub round: bool,
    /// album:ID, playlist:UID:KIND, artist:ID, station:STATION
    pub target: String,
}

impl Playlist {
    pub fn seed(&self) -> String {
        format!("playlist:{}_{}", self.uid, self.kind)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Search {
    pub tracks: Vec<Track>,
    pub artists: Vec<Artist>,
    pub albums: Vec<Album>,
    pub playlists: Vec<Playlist>,
}

/// Строка синхронного текста: с какой секунды и до какой (до метки следующей строки).
#[derive(Clone, Debug, PartialEq)]
pub struct SyncLine {
    pub from: f32,
    pub to: Option<f32>,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct Lyrics {
    /// Пустой текст — проигрыш: строка есть, но не видна.
    pub synced: Vec<SyncLine>,
    /// Правообладатель текста («Источник: …»).
    pub source: String,
    pub text: Vec<String>,
    pub writers: String,
}

/// Что окно «О треке» берёт из `full-info`: описание и альбом (подкаст, книга).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackInfo {
    pub short_description: String,
    pub album_id: Option<String>,
    pub album_title: String,
}

/// Участники записи (`tracks/{id}/credits`): пары «роль — имя» в порядке ответа. Подписи
/// ролей приходят с сервера.
pub fn parse_credits(v: &Value) -> Vec<(String, String)> {
    v.get("credits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let title = c.get("title")?.as_str()?.trim();
            let value = c.get("value")?.as_str()?.trim();
            (!title.is_empty() && !value.is_empty()).then(|| (title.to_string(), value.to_string()))
        })
        .collect()
}

/// Текст из HTML описания выпуска: теги убираются, `<br>` и абзацы — переводы строк,
/// сущности раскрываются. Оригинал вставляет HTML как есть, Slint его не рисует.
pub fn plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find('>') else {
            out.push_str(&rest[i..]);
            rest = "";
            break;
        };
        let tag = rest[i + 1..i + j].trim_start_matches('/').to_ascii_lowercase();
        let name = tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("");
        if matches!(name, "br" | "p" | "div" | "li") && !out.ends_with('\n') && !out.is_empty() {
            out.push('\n');
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    let out = out
        .replace("&nbsp;", "\u{a0}")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&laquo;", "«")
        .replace("&raquo;", "»")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    out.lines().map(str::trim_end).collect::<Vec<_>>().join("\n").trim().to_string()
}

/// Откуда брать следующий пакет волны.
pub enum WaveSession {
    New,
    /// Новая «Моя волна» с этими настройками (seeds `setting…`).
    Tuned(Vec<String>),
    Next(String),
    Clone(String),
}

/// Группа настроек «Моей волны»: «По характеру», «Под настроение» или «По языку».
#[derive(Clone, Debug)]
pub struct WaveSettingGroup {
    pub name: String,
    pub options: Vec<WaveSettingOption>,
}

#[derive(Clone, Debug)]
pub struct WaveSettingOption {
    pub name: String,
    pub seed: String,
    pub image: Option<String>,
    /// «Любое»: настройка не задана.
    pub any: bool,
}

pub struct Batch {
    pub tracks: Vec<Track>,
    pub liked: Vec<String>,
    pub batch_id: String,
    /// Сессия ротора, в которой получены треки (пусто — старый API станций).
    pub session: String,
}

#[derive(Clone, Debug)]
pub struct Account {
    pub uid: String,
    pub login: String,
    pub has_plus: bool,
}

#[derive(Clone)]
pub struct Api {
    #[cfg(test)]
    test_base: Option<String>,
    http: Client,
    token: String,
}

fn s(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn str_of(v: &Value, key: &str) -> String {
    s(v.get(key)).unwrap_or_default()
}

pub(crate) fn hex_color(v: Option<&Value>) -> Option<[u8; 3]> {
    let h = v?.as_str()?.trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

fn artists_of(v: &Value) -> Vec<Named> {
    v.get("artists").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(named).collect()).unwrap_or_default()
}

fn named(x: &Value) -> Option<Named> {
    // `decomposed` приходит парами «разделитель, исполнитель»: `[" & ", {…}, ", ", {…}]`;
    // как у оригинала (модуль 53399), берётся исполнитель, перед которым стоит строка.
    let decomposed = x.get("decomposed").and_then(|d| d.as_array()).map(|d| {
        d.windows(2).filter(|w| w[0].is_string()).filter_map(|w| named(&w[1])).collect()
    });
    Some(Named {
        id: s(x.get("id")).unwrap_or_default(),
        name: x.get("name")?.as_str()?.to_string(),
        cover: x.pointer("/cover/uri").and_then(|u| u.as_str()).map(String::from),
        cutout: x.pointer("/cutoutCover/uri").and_then(|u| u.as_str()).map(String::from),
        various: x.get("various").and_then(|v| v.as_bool()).unwrap_or(false),
        decomposed: decomposed.unwrap_or_default(),
    })
}

fn join_names(a: &[Named]) -> String {
    a.iter().map(|n| n.name.as_str()).collect::<Vec<_>>().join(", ")
}

fn artist_track_pages(mut fetch: impl FnMut(usize) -> Res<Value>) -> Res<Vec<Track>> {
    let mut out = Vec::new();
    let mut pages = std::collections::HashSet::new();
    let mut seen = 0;
    for page in 0.. {
        let response = fetch(page)?;
        let tracks = response.get("tracks").and_then(Value::as_array).ok_or("нет списка треков исполнителя")?;
        // Некоторые ответы повторяют несколько страниц по кругу.
        let ids: Vec<_> = tracks.iter().map(|t| s(t.get("id"))).collect();
        if tracks.is_empty() || !pages.insert(ids) {
            break;
        }
        seen += tracks.len();
        out.extend(tracks.iter().filter_map(parse_track));
        let total = response.pointer("/pager/total").and_then(Value::as_u64);
        if total.filter(|n| *n > 0).map_or(tracks.len() < 100, |n| seen >= n as usize) {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
#[test]
fn artist_list_counts_unavailable_entries_and_reads_past_ten_pages() {
    let tracks = artist_track_pages(|page| {
        assert!(page <= 10);
        Ok(json!({"pager":{"total": 11}, "tracks":[{"id":page, "available": page > 0, "title":"A"}]}))
    }).unwrap();
    assert_eq!(tracks.len(), 10);
    assert_eq!(tracks.last().unwrap().id, "10");
    let cyclic = artist_track_pages(|page| {
        assert!(page < 3);
        Ok(json!({"tracks":vec![json!({"id":page % 2,"title":"A"}); 100]}))
    }).unwrap();
    assert_eq!(cyclic.len(), 200);
}

fn playlist_entry_track(item: &Value, mut track: Track, revision: Option<u64>, index: usize) -> Track {
    track.playlist_slot = revision.map(|revision| Box::new(PlaylistSlot { revision, index, album: s(item.get("albumId")) }));
    track
}

fn playlist_remove_index(list: &Value, track: &Track, first_match: bool) -> Res<usize> {
    let items = list.get("tracks").and_then(Value::as_array).ok_or("нет списка треков")?;
    let Some(slot) = track.playlist_slot.as_ref() else {
        if !first_match { return Err("Нет ревизии показанного плейлиста. Обновите список".into()); }
        // Трек открыт не из этого плейлиста: убираем первое его вхождение.
        return items
            .iter()
            .position(|item| s(item.get("id")).or_else(|| s(item.pointer("/track/id"))).as_ref() == Some(&track.id))
            .ok_or_else(|| "трека нет в плейлисте".into());
    };
    if list.get("revision").and_then(Value::as_u64) != Some(slot.revision) {
        return Err("Плейлист изменился. Выберите трек ещё раз после обновления".into());
    }
    let item = items.get(slot.index).ok_or("трек уже отсутствует в плейлисте")?;
    let id = s(item.get("id")).or_else(|| s(item.pointer("/track/id")));
    if id.as_ref() != Some(&track.id) || s(item.get("albumId")) != slot.album {
        return Err("Запись плейлиста изменилась. Обновите список".into());
    }
    Ok(slot.index)
}

#[cfg(test)]
#[test]
fn removal_uses_unfiltered_server_order() {
    let track = parse_track(&json!({"id": 7, "title": "A"})).unwrap();
    let list = json!({"revision":12,"tracks":[{"id":1,"available":false},{"id":7,"albumId":3},{"id":7,"albumId":3}]});
    let selected = playlist_entry_track(&list["tracks"][2], track.clone(), Some(12), 2);
    assert_eq!(playlist_remove_index(&list, &selected, false), Ok(2));
    let mut changed = list.clone();
    changed["revision"] = json!(13);
    assert!(playlist_remove_index(&changed, &selected, false).is_err());
    assert!(playlist_remove_index(&list, &track, false).is_err());
    assert_eq!(playlist_remove_index(&list, &track, true), Ok(1));
}

pub(crate) fn parse_track(v: &Value) -> Option<Track> {
    if v.get("available").and_then(|x| x.as_bool()) == Some(false) {
        return None;
    }
    let id = s(v.get("id"))?;
    let title = v.get("title")?.as_str()?.to_string();
    let version = str_of(v, "version");
    let artist_list = artists_of(v);
    let album = v.get("albums").and_then(|a| a.as_array()).and_then(|a| a.first());
    let li = v.get("lyricsInfo");
    let flag = |k: &str| li.and_then(|l| l.get(k)).and_then(|x| x.as_bool()).unwrap_or(false);
    Some(Track {
        playlist_slot: None,
        list_position: None,
        returned_to_queue: false,
        id,
        album_id: album.and_then(|a| s(a.get("id"))),
        title,
        version,
        artists: join_names(&artist_list),
        artist_list,
        duration_ms: v.get("durationMs").and_then(|d| d.as_u64()).unwrap_or(0),
        cover: v.get("coverUri").and_then(|c| c.as_str()).map(String::from),
        cutout: v.pointer("/cutoutCover/uri").and_then(|c| c.as_str()).map(String::from),
        explicit: v.get("contentWarning").and_then(|c| c.as_str()) == Some("explicit")
            || v.get("explicit").and_then(|c| c.as_bool()).unwrap_or(false),
        lyrics: flag("hasAvailableSyncLyrics") || flag("hasAvailableTextLyrics"),
        best: album.and_then(|a| a.get("bests")).and_then(Value::as_array).is_some_and(|b| b.iter().any(|x| s(Some(x)) == s(v.get("id")))),
        color: hex_color(v.pointer("/derivedColors/average")),
        album_title: album.map(|a| str_of(a, "title")).unwrap_or_default(),
        year: album.and_then(|a| a.get("year")).and_then(|y| y.as_u64()).map(|y| y as u32),
        position: album.and_then(|a| a.pointer("/trackPosition/index")).and_then(|y| y.as_u64()).map(|y| y as u32),
        batch_id: String::new(),
        mood: mood_of(v),
        kind: str_of(v, "type"),
        disk: None,
        pub_date: v.get("pubDate").and_then(Value::as_str).and_then(local_day),
    })
}

/// День по местному времени из даты ISO 8601 с поясом; без времени — как есть.
fn local_day(iso: &str) -> Option<chrono::NaiveDate> {
    match chrono::DateTime::parse_from_rfc3339(iso) {
        Ok(t) => Some(t.with_timezone(&chrono::Local).date_naive()),
        Err(_) => chrono::NaiveDate::parse_from_str(iso.get(..10)?, "%Y-%m-%d").ok(),
    }
}

/// Треки всех томов альбома одним списком. Как `makeFlatVolumeItems` оригинала: заголовок
/// «Диск N» стоит перед каждым томом, только если томов больше одного; номер —
/// `albums[0].trackPosition.volume` первого трека тома.
fn album_tracks(v: &Value) -> Vec<Track> {
    let vols: Vec<&Vec<Value>> = v.get("volumes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_array).collect();
    let bests: Vec<String> = v.get("bests").and_then(Value::as_array).into_iter().flatten().filter_map(|x| s(Some(x))).collect();
    let mut tracks: Vec<Track> = Vec::new();
    for (k, vol) in vols.iter().enumerate() {
        let start = tracks.len();
        tracks.extend(vol.iter().filter_map(parse_track).map(|mut t| {
            t.best |= bests.contains(&t.id);
            t
        }));
        if vols.len() > 1 {
            if let Some(first) = tracks.get_mut(start) {
                let number = vol.first().and_then(|t| t.pointer("/albums/0/trackPosition/volume")).and_then(Value::as_u64);
                first.disk = Some(number.map_or(k as u32 + 1, |n| n as u32));
            }
        }
    }
    tracks
}

fn mood_of(v: &Value) -> Option<Mood> {
    let p = v.get("trackParameters")?;
    let f = |k: &str| p.get(k).and_then(|x| x.as_f64()).map(|x| x as f32);
    Some(Mood { hue: f("hue")?, energy: f("energy").unwrap_or(0.5) })
}

pub(crate) fn parse_artist(v: &Value) -> Option<Artist> {
    Some(Artist {
        id: s(v.get("id"))?,
        name: v.get("name")?.as_str()?.to_string(),
        cover: v
            .pointer("/cover/uri")
            .or_else(|| v.get("ogImage"))
            .and_then(|u| u.as_str())
            .map(String::from),
        color: hex_color(v.pointer("/derivedColors/average")),
    })
}

pub(crate) fn parse_album(v: &Value) -> Option<Album> {
    let artist_list = artists_of(v);
    Some(Album {
        id: s(v.get("id"))?,
        title: v.get("title")?.as_str()?.to_string(),
        artists: join_names(&artist_list),
        artist_list,
        year: v
            .get("year")
            .and_then(|y| y.as_u64())
            .and_then(|y| u32::try_from(y).ok())
            .or_else(|| v.get("releaseDate").and_then(|d| d.as_str()).and_then(|d| d.get(..4)).and_then(|y| y.parse().ok())),
        kind: s(v.get("type")).or_else(|| s(v.get("albumType"))).unwrap_or_default(),
        cover: v
            .get("coverUri")
            .or_else(|| v.pointer("/cover/uri"))
            .and_then(|c| c.as_str())
            .map(String::from),
        likes: v.get("likesCount").and_then(|c| c.as_u64()).unwrap_or(0),
        label: v.pointer("/labels/0/name").and_then(|l| l.as_str()).unwrap_or("").to_string(),
        label_id: v.pointer("/labels/0/id").and_then(label_id),
        artist_cover: v.pointer("/artists/0/cover/uri").and_then(|u| u.as_str()).map(String::from),
        about: matches!(str_of(v, "type").as_str(), "podcast" | "audiobook" | "fairy-tale").then(|| {
            Box::new(AlbumAbout {
                description: plain_text(&str_of(v, "description")),
                explicit: str_of(v, "contentWarning") == "explicit",
                duration_sec: v.get("durationSec").and_then(Value::as_u64).unwrap_or(0),
                labels: v
                    .get("labels")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|l| match l.as_str() {
                        Some(name) => Some((None, name.to_string())),
                        None => Some((l.get("id").and_then(label_id), l.get("name")?.as_str()?.to_string())),
                    })
                    .collect(),
            })
        }),
    })
}

fn label_id(id: &Value) -> Option<NonZeroU64> {
    match id.as_str() {
        Some(id) => id.parse().ok(),
        None => id.as_u64().and_then(NonZeroU64::new),
    }
}

pub(crate) fn parse_playlist(v: &Value) -> Option<Playlist> {
    let cover = v.get("cover");
    let mut covers: Vec<String> = Vec::new();
    if let Some(c) = cover {
        if let Some(u) = c.get("uri").and_then(|u| u.as_str()) {
            covers.push(u.to_string());
        } else if let Some(items) = c.get("itemsUri").and_then(|i| i.as_array()) {
            covers.extend(items.iter().filter_map(|i| i.as_str()).take(4).map(String::from));
        }
    }
    if covers.is_empty() {
        if let Some(og) = v.get("ogImage").and_then(|o| o.as_str()) {
            covers.push(og.to_string());
        }
    }
    let owner = v.get("owner");
    Some(Playlist {
        uid: s(v.get("uid")).or_else(|| s(owner?.get("uid")))?,
        kind: s(v.get("kind"))?,
        title: str_of(v, "title"),
        owner: owner.map(|o| str_of(o, "name")).filter(|n| !n.is_empty()).or_else(|| owner.map(|o| str_of(o, "login"))).unwrap_or_default(),
        covers,
        description: str_of(v, "description"),
        modified: str_of(v, "modified"),
        color: hex_color(v.pointer("/derivedColors/average")),
        likes: v.get("likesCount").and_then(|c| c.as_u64()).unwrap_or(0),
        login: owner.map(|o| str_of(o, "login")).unwrap_or_default(),
        track_count: v.get("trackCount").and_then(|c| c.as_u64()).unwrap_or(0),
    })
}

static LANG: std::sync::RwLock<String> = std::sync::RwLock::new(String::new());

/// «Меньше ИИ»: оригинал шлёт его заголовком в запросах сессий ротора.
pub static LESS_AI: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// «Треки 18+»: выключено — новая сессия волны просит без них (`allowExplicit`), а плеер
/// пропускает треки с пометкой E, как оригинал с фильтром очереди.
pub static ALLOW_EXPLICIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// «Добавлять треки в конец плейлиста».
pub static ADD_TO_END: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn allow_explicit() -> bool {
    ALLOW_EXPLICIT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Время для фидбека сессий — ISO 8601 в UTC, как `new Date().toISOString()`.
pub fn iso_now() -> String {
    let d = now();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Дата из числа дней с 1970-01-01 (алгоритм civil_from_days).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

/// Фидбек сессии ротора: radioStarted / trackStarted / trackFinished / skip.
pub fn session_event(
    kind: &str,
    track: Option<&str>,
    played: Option<f64>,
    length: Option<f64>,
    batch_id: &str,
    from: &str,
) -> Value {
    let mut event = json!({ "type": kind, "timestamp": iso_now() });
    if kind == "radioStarted" {
        event["from"] = json!(from);
    }
    if let Some(t) = track {
        event["trackId"] = json!(t);
    }
    if let Some(p) = played {
        event["totalPlayedSeconds"] = json!(p);
    }
    if let Some(l) = length {
        event["trackLengthSeconds"] = json!(l);
    }
    let mut body = json!({ "event": event, "from": from });
    if !batch_id.is_empty() && kind != "radioStarted" {
        body["batchId"] = json!(batch_id);
    }
    body
}

fn parse_batch(v: &Value, session: String) -> Res<Batch> {
    let batch_id = str_of(v, "batchId");
    let mut tracks = Vec::new();
    let mut liked = Vec::new();
    for it in v.get("sequence").and_then(|s| s.as_array()).into_iter().flatten() {
        if let Some(mut t) = it.get("track").and_then(parse_track) {
            t.batch_id = batch_id.clone();
            if it.get("liked").and_then(|x| x.as_bool()) == Some(true) {
                liked.push(t.id.clone());
            }
            tracks.push(t);
        }
    }
    if tracks.is_empty() {
        return Err("волна вернула пустой список".into());
    }
    Ok(Batch { tracks, liked, batch_id, session })
}

/// Язык ответов сервера (названия блоков, описания).
pub fn set_lang(l: &str) {
    *LANG.write().unwrap() = l.to_string();
}

fn lang() -> String {
    let l = LANG.read().unwrap();
    if l.is_empty() { "ru".into() } else { l.clone() }
}

/// Дата релиза по Москве: «13 октября 2026 г.».
fn release_date(iso: &str) -> String {
    const MONTHS: [&str; 12] = [
        "января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября", "ноября", "декабря",
    ];
    let n = |r: std::ops::Range<usize>| iso.get(r).and_then(|s| s.parse::<u32>().ok());
    let (Some(mut y), Some(mut m), Some(mut d)) = (n(0..4), n(5..7), n(8..10)) else { return String::new() };
    if !(1..=12).contains(&m) {
        return String::new();
    }
    if n(11..13).unwrap_or(0) + 3 >= 24 {
        let days = match m {
            2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        d += 1;
        if d > days {
            d = 1;
            m += 1;
            if m > 12 {
                m = 1;
                y += 1;
            }
        }
    }
    format!("{d} {} {y} г.", MONTHS[m as usize - 1])
}

/// Карточка альбома в сетке: под названием исполнители и «2026 · Сингл».
pub fn album_card(a: &Album) -> Card {
    let year = a.year.map(|y| y.to_string()).unwrap_or_default();
    let kind = album_kind_word(&a.kind);
    Card {
        title: a.title.clone(),
        subtitle: a.artists.clone(),
        year: match (year.is_empty(), kind) {
            (_, "Альбом") => year,
            (true, k) => k.to_string(),
            (false, k) => format!("{year} · {k}"),
        },
        likes: None,
        covers: a.cover.iter().cloned().collect(),
        round: false,
        explicit: false,
        target: format!("album:{}", a.id),
        kind: a.kind.clone(),
    }
}

pub fn playlist_card(p: &Playlist) -> Card {
    Card {
        title: p.title.clone(),
        subtitle: String::new(),
        year: String::new(),
        likes: None,
        covers: p.covers.clone(),
        round: false,
        explicit: false,
        target: format!("playlist:{}:{}", p.uid, p.kind),
        kind: String::new(),
    }
}

pub fn artist_card(a: &Artist) -> Card {
    Card {
        title: a.name.clone(),
        subtitle: String::new(),
        year: String::new(),
        likes: None,
        covers: a.cover.iter().cloned().collect(),
        round: true,
        explicit: false,
        target: format!("artist:{}", a.id),
        kind: String::new(),
    }
}

/// Блок «Новый релиз» исполнителя: `{ release: { album, artists, releaseDate } }`.
fn release_card(v: &Value) -> Option<Card> {
    let rel = v.get("release")?;
    let al = merged(rel, "album")?;
    let a = parse_album(&al)?;
    let meta: Vec<String> = [release_date(&str_of(rel, "releaseDate")), album_kind_word(&a.kind).to_string()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    Some(Card {
        title: a.title.clone(),
        subtitle: a.artists.clone(),
        year: meta.join(" · "),
        likes: None,
        covers: a.cover.iter().cloned().collect(),
        round: false,
        explicit: false,
        target: format!("album:{}", a.id),
        kind: a.kind.clone(),
    })
}

pub fn album_kind_word(kind: &str) -> &'static str {
    match kind {
        "single" => "Сингл",
        "compilation" => "Сборник",
        "podcast" => "Подкаст",
        "audiobook" => "Аудиокнига",
        _ => "Альбом",
    }
}

fn parse_pin(v: &Value) -> Option<Pin> {
    let d = v.get("data")?;
    let cover = |p: &str| d.pointer(p).and_then(|u| u.as_str()).map(String::from);
    Some(match v.get("type")?.as_str()? {
        "album_item" => Pin {
            title: str_of(d, "title"),
            subtitle: album_kind_word(&str_of(d, "albumType")).into(),
            cover: cover("/cover/uri"),
            round: false,
            target: format!("album:{}", s(d.get("id"))?),
        },
        "playlist_item" => Pin {
            title: str_of(d, "title"),
            subtitle: "Плейлист".into(),
            cover: cover("/cover/uri"),
            round: false,
            target: format!("playlist:{}:{}", s(d.get("uid"))?, s(d.get("kind"))?),
        },
        "artist_item" => Pin {
            title: str_of(d, "name"),
            subtitle: "Артист".into(),
            cover: cover("/cover/uri"),
            round: true,
            target: format!("artist:{}", s(d.get("id"))?),
        },
        "wave_item" => Pin {
            title: str_of(d, "title"),
            subtitle: str_of(d, "header"),
            cover: cover("/agent/cover/uri").or_else(|| cover("/backgroundImageUrl")),
            round: true,
            target: format!("station:{}", str_of(d, "stationId")),
        },
        other => {
            crate::config::log(format!("закреп неизвестного типа {other}"));
            return None;
        }
    })
}

/// В блоках лендинга исполнители и дата релиза лежат рядом с сущностью, а не внутри неё.
pub(crate) fn merged(data: &Value, key: &str) -> Option<Value> {
    let mut v = data.get(key)?.clone();
    if let Some(obj) = v.as_object_mut() {
        for k in ["artists", "releaseDate", "likesCount", "trackCount"] {
            if !obj.contains_key(k) {
                if let Some(x) = data.get(k) {
                    obj.insert(k.to_string(), x.clone());
                }
            }
        }
    }
    Some(v)
}

/// Карточка из блока лендинга: альбом, плейлист, исполнитель, подборка.
#[derive(Clone, Debug)]
pub struct Card {
    pub title: String,
    pub subtitle: String,
    pub year: String,
    pub likes: Option<u64>,
    pub covers: Vec<String>,
    pub round: bool,
    pub explicit: bool,
    /// album:ID, playlist:UID:KIND, artist:ID, tag:ID
    pub target: String,
    /// Тип альбома (`podcast`, `audiobook`, …), у остальных карточек пусто.
    pub kind: String,
}

pub fn parse_card(it: &Value) -> Option<Card> {
    let d = it.get("data")?;
    let explicit = |v: &Value| v.get("contentWarning").and_then(|c| c.as_str()) == Some("explicit");
    Some(match it.get("type")?.as_str()? {
        "album_item" => {
            let v = merged(d, "album")?;
            let a = parse_album(&v)?;
            Card {
                title: a.title.clone(),
                subtitle: a.artists.clone(),
                year: a.year.map(|y| y.to_string()).unwrap_or_default(),
                likes: None,
                covers: a.cover.iter().cloned().collect(),
                round: false,
                explicit: explicit(&v),
                target: format!("album:{}", a.id),
                kind: a.kind.clone(),
            }
        }
        "liked_playlist_item" | "playlist_item" => {
            let v = merged(d, "playlist")?;
            let p = parse_playlist(&v)?;
            Card {
                title: p.title.clone(),
                subtitle: String::new(),
                year: String::new(),
                likes: d.get("likesCount").and_then(|x| x.as_u64()),
                covers: p.covers.clone(),
                round: false,
                explicit: false,
                target: format!("playlist:{}:{}", p.uid, p.kind),
                kind: String::new(),
            }
        }
        "artist_item" => {
            let a = parse_artist(d.get("artist")?)?;
            Card {
                title: a.name.clone(),
                subtitle: String::new(),
                year: String::new(),
                likes: None,
                covers: a.cover.iter().cloned().collect(),
                round: true,
                explicit: false,
                target: format!("artist:{}", a.id),
                kind: String::new(),
            }
        }
        "track_item" => {
            let t = parse_track(d.get("track")?)?;
            Card {
                title: t.title.clone(),
                subtitle: t.artists.clone(),
                year: String::new(),
                likes: None,
                covers: t.cover.iter().cloned().collect(),
                round: false,
                explicit: t.explicit,
                target: match &t.album_id {
                    Some(a) => format!("album:{a}"),
                    None => format!("track:{}", t.id),
                },
                kind: String::new(),
            }
        }
        "mix_card_item" => Card {
            title: str_of(d, "title"),
            subtitle: String::new(),
            year: String::new(),
            likes: None,
            covers: d
                .get("covers")
                .and_then(|c| c.as_array())
                .map(|a| a.iter().filter_map(|c| c.get("uri")?.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            round: false,
            explicit: false,
            target: d.pointer("/action/weblink").and_then(|w| w.as_str()).map(crate::landing::web_target).unwrap_or_default(),
            kind: String::new(),
        },
        _ => return None,
    })
}

fn cards(v: &Value) -> Vec<Card> {
    v.get("items").and_then(|i| i.as_array()).map(|a| a.iter().filter_map(parse_card).collect()).unwrap_or_default()
}

/// Строка чарта: трек, место и движение.
#[derive(Clone, Debug)]
pub struct ChartTrack {
    pub track: Track,
    pub position: u32,
    /// same, up, down, new
    pub progress: String,
}

/// Страница поиска до ввода запроса — блоки скелета `Search`.
#[derive(Clone, Debug, Default)]
pub struct SearchLanding {
    pub suggestions: Vec<String>,
    pub mixes: Vec<Card>,
    pub missed: Vec<Card>,
    pub new_playlists: Vec<Card>,
    pub chart: Vec<ChartTrack>,
    pub history: Vec<Card>,
}

/// Страница исполнителя — блоки скелета `artist_web`.
#[derive(Clone, Debug, Default)]
pub struct ArtistFull {
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
    pub color: Option<[u8; 3]>,
    pub listeners: Option<u64>,
    pub popular: Vec<Track>,
    pub familiar_tracks: u64,
    pub familiar_albums: u64,
    pub studio: Vec<Card>,
    pub albums: Vec<Card>,
    pub playlists: Vec<Card>,
    pub compilations: Vec<Card>,
    pub similar: Vec<Card>,
    pub release: Option<Card>,
}

fn tabs<T>(v: &Value, key: &str, f: fn(&Value) -> Option<T>) -> Vec<(String, Vec<T>)> {
    v.get("tabs")
        .and_then(|t| t.as_array())
        .map(|tabs| {
            tabs.iter()
                .map(|t| {
                    let items = t
                        .get("items")
                        .and_then(|i| i.as_array())
                        .map(|a| a.iter().filter_map(|i| f(&merged(i.get("data")?, key)?)).collect())
                        .unwrap_or_default();
                    (str_of(t, "title"), items)
                })
                .filter(|(_, items): &(String, Vec<T>)| !items.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_top_artist(v: &Value) -> Option<TopArtist> {
    Some(TopArtist {
        artist: parse_artist(v.get("artist")?)?,
        seconds: v.get("listenTimeSeconds").and_then(|x| x.as_u64()).unwrap_or(0),
        position: v.pointer("/top/position").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        progress: v.pointer("/top/progress").and_then(|x| x.as_str()).unwrap_or("same").to_string(),
    })
}

fn results<T>(v: &Value, key: &str, f: fn(&Value) -> Option<T>) -> Vec<T> {
    v.pointer(&format!("/{key}/results"))
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(f).collect())
        .unwrap_or_default()
}

/// LRC как у оригинала: берётся первая метка строки, конец строки — метка следующей
/// (в том числе пустой `[мм:сс.сс]` без текста), у последней конца может не быть.
fn parse_lrc(text: &str) -> Vec<SyncLine> {
    fn stamp(line: &str) -> Option<(f32, &str)> {
        let rest = line.trim_start().strip_prefix('[')?;
        let end = rest.find(']')?;
        let (m, sec) = rest[..end].split_once(':')?;
        let m: f32 = if m.is_empty() { 0.0 } else { m.parse().ok()? };
        let sec: f32 = if sec.is_empty() { 0.0 } else { sec.parse().ok()? };
        Some((m * 60.0 + sec, &rest[end + 1..]))
    }
    let tagged: Vec<(f32, &str)> = text.lines().filter_map(stamp).collect();
    let mut out = Vec::new();
    for (i, (from, rest)) in tagged.iter().enumerate() {
        if rest.is_empty() {
            continue;
        }
        out.push(SyncLine { from: *from, to: tagged.get(i + 1).map(|n| n.0), text: rest.trim().to_string() });
    }
    out
}

fn now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

fn sign(msg: &str) -> Res<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(SIGN_KEY.as_bytes()).map_err(|e| e.to_string())?;
    mac.update(msg.as_bytes());
    Ok(base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes()))
}

fn xml_tag<'a>(xml: &'a str, name: &str) -> Res<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open).ok_or(format!("нет <{name}> в download-info"))? + open.len();
    let end = xml[start..].find(&close).ok_or(format!("нет </{name}>"))? + start;
    Ok(&xml[start..end])
}

/// Прямая ссылка `get-mp3` из XML download-info.
fn direct_mp3(xml: &str) -> Res<String> {
    let host = xml_tag(xml, "host")?;
    let path = xml_tag(xml, "path")?;
    let ts = xml_tag(xml, "ts")?;
    let sg = xml_tag(xml, "s")?;
    let digest = Md5::digest(format!("{MP3_SALT}{}{sg}", path.get(1..).unwrap_or("")).as_bytes());
    let hash: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("https://{host}/get-mp3/{hash}/{ts}{path}"))
}

/// Какой вариант download-info уже играет: докачка ищет его, а не выбирает качество заново.
#[derive(PartialEq, Eq)]
struct VariantKey {
    codec: String,
    bitrate: u64,
    preview: bool,
}

fn variant_key(x: &Value) -> VariantKey {
    VariantKey {
        codec: x.get("codec").and_then(|c| c.as_str()).unwrap_or("mp3").to_string(),
        bitrate: x.get("bitrateInKbps").and_then(|b| b.as_u64()).unwrap_or(0),
        preview: x.get("preview").and_then(|p| p.as_bool()).unwrap_or(false),
    }
}

fn find_variant<'a>(arr: &'a [Value], key: &VariantKey) -> Option<&'a Value> {
    let mut matches = arr.iter().filter(|x| variant_key(x) == *key);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Вариант под текущее качество: 0 — максимальный mp3, 1 — mp3 до 192, 2 — минимальный mp3.
fn pick_variant(arr: &[Value], quality: u8) -> Option<&Value> {
    let rank = |x: &&Value| {
        (
            !x.get("preview").and_then(|p| p.as_bool()).unwrap_or(false),
            x.get("bitrateInKbps").and_then(|b| b.as_u64()).unwrap_or(0),
        )
    };
    let mp3 = || arr.iter().filter(|x| x.get("codec").and_then(|c| c.as_str()) == Some("mp3"));
    let full = |x: &&Value| !x.get("preview").and_then(|p| p.as_bool()).unwrap_or(false);
    let bitrate = |x: &&Value| x.get("bitrateInKbps").and_then(|b| b.as_u64()).unwrap_or(0);
    match quality {
        2 => mp3().filter(full).min_by_key(bitrate),
        1 => mp3().filter(full).filter(|x| bitrate(x) <= 192).max_by_key(bitrate),
        _ => None,
    }
    .or_else(|| mp3().max_by_key(rank))
    .or_else(|| arr.iter().max_by_key(rank))
}

/// Прямая ссылка на аудио и его формат («MP3 320»).
/// Поле для повторной подписи скрыто: его читает только [`Api::stream_again`].
pub struct StreamUrl {
    pub url: String,
    pub format: String,
    again: Again,
}

impl StreamUrl {
    pub(crate) fn expects_flac(&self) -> bool {
        let codec = match &self.again {
            Again::Variant(key) => &key.codec,
            Again::File { codec, .. } => codec,
        };
        codec.eq_ignore_ascii_case("flac") || codec.eq_ignore_ascii_case("flac-mp4")
    }
}

enum Again {
    /// Тот же вариант download-info.
    Variant(VariantKey),
    /// get-file-info с тем же качеством и одним кодеком.
    File { quality: &'static str, codec: String },
}

fn short(s: &str) -> String {
    s.chars().take(200).collect()
}

/// Ключ волны в Коллекции, как у карты `library.vibes` оригинала: сиды без повторов, по
/// порядку, через запятую.
pub fn wave_key(seeds: &[String]) -> String {
    let mut seeds: Vec<&str> = seeds.iter().map(String::as_str).collect();
    seeds.sort_unstable();
    seeds.dedup();
    seeds.join(",")
}

/// Ответ `account/experiments/details` → имена экспериментов с группой `on`.
fn experiments_on(v: &Value) -> std::collections::HashSet<String> {
    v.as_object()
        .map(|m| m.iter().filter(|(_, e)| e.get("group").and_then(|g| g.as_str()) == Some("on")).map(|(k, _)| k.clone()).collect())
        .unwrap_or_default()
}

/// Ответ `collection/sync` → ключи волн из `likedWaves`.
fn parse_liked_waves(v: &Value) -> Option<std::collections::HashSet<String>> {
    let liked = v.pointer("/values/likedWaves/values/liked")?.as_array()?;
    Some(
        liked
            .iter()
            .filter_map(|w| w.get("seeds")?.as_array())
            .map(|seeds| wave_key(&seeds.iter().filter_map(|s| s.as_str().map(String::from)).collect::<Vec<_>>()))
            .collect(),
    )
}

impl Api {
    pub fn new(token: &str) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(10))
            .user_agent("Yandex-Music-API")
            .gzip(true)
            .build()
            .expect("http client");
        Api {
            http, token: token.trim().to_string(),
            #[cfg(test)]
            test_base: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn local_server(base: String) -> Self {
        Self { test_base: Some(base), http: Client::builder().no_proxy().build().unwrap(), token: String::new() }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Настройки аккаунта: `aiContentReductionEnabled` и прочее.
    pub fn account_settings(&self) -> Res<Value> {
        self.get("/account/settings", &[])
    }

    pub fn set_account_setting(&self, key: &str, value: &str) -> Res<()> {
        self.send(self.req(Method::POST, "/account/settings").form(&[(key, value)])).map(|_| ())
    }

    /// Запрос к API или по адресу из ответа сервера. Токен добавляется, только если адрес
    /// https и на хосте Яндекса: подменённый ответ не уведёт его на чужой сервер.
    fn req(&self, method: Method, path_or_url: &str) -> RequestBuilder {
        self.req_as(method, path_or_url, ANDROID_CLIENT)
    }

    /// Запрос от имени десктопного клиента, с теми же заголовками, что у оригинала.
    /// Заголовок клиента ровно один: reqwest не заменяет заголовок, а добавляет второй.
    fn desktop_req(&self, method: Method, path: &str) -> RequestBuilder {
        self.req_as(method, path, crate::client::desktop_client())
            .header("X-Yandex-Music-Device", crate::client::device_header())
            .header("X-Yandex-Music-Without-Invocation-Info", "1")
    }

    fn req_as(&self, method: Method, path_or_url: &str, client: &str) -> RequestBuilder {
        let url = if path_or_url.starts_with("https://") || path_or_url.starts_with("http://") {
            path_or_url.to_string()
        } else {
            let base = BASE;
            #[cfg(test)]
            let base = self.test_base.as_deref().unwrap_or(base);
            format!("{base}{path_or_url}")
        };
        let trusted = reqwest::Url::parse(&url).is_ok_and(|u| token_allowed(&u));
        let mut rb = self
            .http
            .request(method, url)
            .header("X-Yandex-Music-Client", client)
            .header("Accept-Language", lang());
        if trusted && !self.token.is_empty() {
            rb = rb.header("Authorization", format!("OAuth {}", self.token));
        }
        rb
    }

    fn send_text(&self, rb: RequestBuilder) -> Res<(reqwest::StatusCode, String)> {
        let resp = rb.send().map_err(|e| format!("сеть: {}", crate::config::chain(&e)))?;
        let status = resp.status();
        let text = resp.text().map_err(|e| format!("сеть: {}", crate::config::chain(&e)))?;
        Ok((status, text))
    }

    /// Запрос к API, возвращает поле `result`.
    fn send(&self, rb: RequestBuilder) -> Res<Value> {
        let (status, text) = self.send_text(rb)?;
        let v: Value = serde_json::from_str(&text).map_err(|_| format!("HTTP {status}: {}", short(&text)))?;
        if !status.is_success() {
            let msg = v
                .pointer("/error/message")
                .or_else(|| v.pointer("/error/name"))
                .and_then(|m| m.as_str())
                .unwrap_or("");
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(format!("нет доступа (HTTP {status}) — токен не подошёл или истёк. {msg}"));
            }
            return Err(format!("HTTP {status}: {msg}"));
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Res<Value> {
        self.send(self.req(Method::GET, path).query(query))
    }

    pub fn account(&self) -> Res<Account> {
        let v = self.get("/account/status", &[])?;
        let acc = v.get("account").ok_or("в ответе нет account")?;
        let uid = s(acc.get("uid")).ok_or("Яндекс не узнал токен — нужно войти заново")?;
        Ok(Account {
            uid,
            login: str_of(acc, "login"),
            has_plus: v.pointer("/plus/hasPlus").and_then(|x| x.as_bool()).unwrap_or(false),
        })
    }

    /// Имя для показа и ссылка на аватар 100×100.
    pub fn about(&self) -> Res<(String, Option<String>)> {
        let v = self.get("/account/about", &[])?;
        let name = s(v.get("publicName")).filter(|n| !n.is_empty()).unwrap_or_else(|| str_of(&v, "login"));
        let avatar = s(v.get("avatarId")).map(|id| format!("https://avatars.yandex.net/get-yapic/{id}/islands-retina-50"));
        Ok((name, avatar))
    }

    /// Блоки лендингов отвечают так же, как официальному приложению для Windows.
    #[cfg(not(target_os = "android"))]
    pub fn get_raw(&self, path: &str) -> Res<Value> {
        self.send_raw(self.desktop_req(Method::GET, path))
    }

    /// На телефоне блоки как у мобильного клиента: сервер собирает страницы по его версии.
    #[cfg(target_os = "android")]
    pub fn get_raw(&self, path: &str) -> Res<Value> {
        let rb = self
            .req_as(Method::GET, path, crate::client::ANDROID_APP_CLIENT)
            .header("X-Yandex-Music-Device", crate::client::mobile_device_header());
        self.send_raw(rb)
    }

    pub fn post_raw(&self, path: &str, body: &Value) -> Res<Value> {
        self.send_raw(self.desktop_req(Method::POST, path).json(body))
    }

    fn send_raw(&self, rb: RequestBuilder) -> Res<Value> {
        let (status, text) = self.send_text(rb)?;
        if !status.is_success() {
            return Err(format!("HTTP {status}: {}", short(&text)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        Ok(v.get("result").cloned().unwrap_or(v))
    }

    /// Трейлер исполнителя, альбома или плейлиста: заголовок и несколько треков.
    /// `path` — `artists/<id>`, `albums/<id>` или `users/<uid>/playlists/<kind>`.
    pub fn trailer(&self, path: &str) -> Res<(String, Vec<Track>)> {
        let v = self.get_raw(&format!("/{path}/trailer"))?;
        let t = v.get("trailer").unwrap_or(&v);
        let title = t.get("title").and_then(|x| x.as_str()).unwrap_or("Трейлер").to_string();
        let tracks: Vec<Track> = t
            .get("tracks")
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(parse_track).collect())
            .or_else(|| v.get("track").and_then(parse_track).map(|t| vec![t]))
            .unwrap_or_default();
        if tracks.is_empty() {
            return Err("трейлер недоступен".into());
        }
        Ok((title, tracks))
    }

    /// Обложка «Мне нравится» — это плейлист kind 3.
    pub fn likes_cover(&self, uid: &str) -> Option<String> {
        let v = self.get(&format!("/users/{uid}/playlists/3"), &[]).ok()?;
        v.pointer("/cover/uri").and_then(|u| u.as_str()).map(String::from)
    }

    pub fn collection_likes(&self) -> Res<(u64, Vec<Track>)> {
        let likes = self.get_raw("/landing-blocks/collection/playlist-with-likes?count=8")?;
        let count = likes.pointer("/summary/count").and_then(|c| c.as_u64()).unwrap_or(0);
        let tracks = likes.get("tracks").and_then(|t| t.as_array()).map(|a| a.iter().filter_map(parse_track).collect()).unwrap_or_default();
        Ok((count, tracks))
    }

    pub fn collection(&self, uid: &str) -> Res<Collection> {
        let (likes_count, likes_preview) = self.collection_likes()?;
        let top = self.get_raw("/personal/top/artists/month?count=5").unwrap_or_default();
        let pls = self.get_raw("/landing-blocks/collection/playlists-liked-and-playlists-created?count=8").unwrap_or_default();
        let albums = self.get_raw("/landing-blocks/collection/albums-liked-and-albums-presaved?count=8").unwrap_or_default();
        let likes_cover = self.likes_cover(uid);
        Ok(Collection {
            likes_count,
            likes_cover,
            likes_preview,
            top_artists: top.get("artists").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(parse_top_artist).collect()).unwrap_or_default(),
            playlist_tabs: tabs(&pls, "playlist", parse_playlist).into(),
            album_tabs: tabs(&albums, "album", parse_album).into(),
        })
    }

    pub fn search_landing(&self) -> Res<SearchLanding> {
        let sug = self.get_raw("/search/suggestions/q2v").unwrap_or_default();
        let chart = self.get_raw("/landing/block/chart").unwrap_or_default();
        Ok(SearchLanding {
            suggestions: sug
                .get("items")
                .and_then(|i| i.as_array())
                .map(|a| a.iter().filter_map(|x| x.get("query")?.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            mixes: cards(&self.get_raw("/landing/block/mixes/mixes_music")?),
            missed: cards(&self.get_raw("/landing/block/editorial/compilation/foreign").unwrap_or_default()),
            new_playlists: cards(&self.get_raw("/landing-blocks/new-playlists").unwrap_or_default()),
            chart: chart
                .pointer("/chart/tracks")
                .and_then(|t| t.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| {
                            Some(ChartTrack {
                                track: parse_track(x.get("track")?)?,
                                position: x.pointer("/chart/position").and_then(|p| p.as_u64()).unwrap_or(0) as u32,
                                progress: x.pointer("/chart/progress").and_then(|p| p.as_str()).unwrap_or("same").to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            history: cards(&self.get_raw("/landing-blocks/history").unwrap_or_default()),
        })
    }

    pub fn artist_full(&self, id: &str) -> Res<ArtistFull> {
        let info = self.get_raw(&format!("/artists/{id}/info"))?;
        let a = info.get("artist").and_then(parse_artist).ok_or("нет данных об исполнителе")?;
        let tracks = self.get_raw(&format!("/artists/{id}/tracks")).unwrap_or_default();
        let fam = self.get_raw(&format!("/artists/{id}/familiar-you/info?withWaveInfo=true&withCollectionInfo=true")).unwrap_or_default();
        let block = |b: &str| cards(&self.get_raw(&format!("/artists/{id}/blocks/{b}")).unwrap_or_default());
        // Сервер отдаёт альбомы вперемешку, у оригинала новые идут первыми (#52).
        let by_year = |mut v: Vec<Card>| {
            v.sort_by_key(|c| std::cmp::Reverse(c.year.get(..4).and_then(|y| y.parse::<u32>().ok()).unwrap_or(0)));
            v
        };
        Ok(ArtistFull {
            id: a.id.clone(),
            name: a.name.clone(),
            cover: a.cover.clone(),
            color: a.color,
            listeners: info.pointer("/stats/lastMonthListeners").and_then(|x| x.as_u64()),
            popular: tracks.get("tracks").and_then(|t| t.as_array()).map(|a| a.iter().filter_map(parse_track).take(5).collect()).unwrap_or_default(),
            familiar_tracks: fam.pointer("/collection/trackCount").and_then(|x| x.as_u64()).unwrap_or(0)
                + fam.pointer("/wave/trackCount").and_then(|x| x.as_u64()).unwrap_or(0),
            familiar_albums: fam.pointer("/collection/albumCount").and_then(|x| x.as_u64()).unwrap_or(0),
            studio: by_year(block("artist-studio-albums")),
            albums: by_year(block("artist-albums")),
            playlists: block("artist-playlists"),
            compilations: block("artist-compilations"),
            similar: block("similar-artists"),
            release: self.get_raw(&format!("/artists/{id}/blocks/artist-release")).ok().and_then(|v| release_card(&v)),
        })
    }

    /// Закрепить в боковой панели или открепить: album:ID, artist:ID, playlist:UID:KIND, station:ID.
    pub fn pin(&self, target: &str, pin: bool) -> Res<()> {
        let method = if pin { Method::PUT } else { Method::DELETE };
        let (path, query, body): (&str, Vec<(&str, String)>, Value) = if let Some(st) = target.strip_prefix("station:") {
            ("/pin/wave", vec![("seeds", st.to_string())], json!({ "seeds": [st] }))
        } else {
            match target.split(':').collect::<Vec<_>>().as_slice() {
                ["album", id] => ("/pin/album", vec![("id", id.to_string())], json!({ "id": id })),
                ["artist", id] => ("/pin/artist", vec![("id", id.to_string())], json!({ "id": id })),
                ["playlist", uid, kind] => {
                    ("/pin/playlist", vec![("uid", uid.to_string()), ("kind", kind.to_string())], json!({ "uid": uid, "kind": kind }))
                }
                _ => return Err(format!("нельзя закрепить {target}")),
            }
        };
        let (status, text) = self.send_text(self.desktop_req(method, path).query(&query).json(&body))?;
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("HTTP {status}: {}", short(&text)))
        }
    }

    /// Включённые серверные эксперименты оригинала (`account/experiments/details`): имена с
    /// группой `on`, как у `checkExperiment(имя, "on")`.
    pub fn experiments_on(&self) -> Res<std::collections::HashSet<String>> {
        let v = self.get_raw("/account/experiments/details")?;
        Ok(experiments_on(&v))
    }

    /// Волны в Коллекции (ключи — `wave_key`): `collection/sync` только с `likedWaves`, как
    /// `library.getData([LIKED_VIBES])` оригинала.
    pub fn liked_waves(&self) -> Res<std::collections::HashSet<String>> {
        let v = self.post_raw("/collection/sync", &json!({ "likedWaves": { "allValuesRequired": true } }))?;
        parse_liked_waves(&v).ok_or_else(|| "в ответе нет likedWaves".into())
    }

    /// «Нравится» у волны: `collection/v1/waves/like` или `unlike`, сиды — без повторов и по
    /// порядку, как в `library.toggleVibeLike` оригинала.
    pub fn like_wave(&self, seeds: &[String], like: bool) -> Res<()> {
        let path = if like { "/collection/v1/waves/like" } else { "/collection/v1/waves/unlike" };
        let key = wave_key(seeds);
        let seeds: Vec<&str> = key.split(',').collect();
        self.post_raw(path, &json!({ "waves": [{ "seeds": seeds }] })).map(|_| ())
    }

    /// «Поделиться» волной: `PUT wave/v1/shares` с сидами отдаёт `shareId`, ссылка —
    /// `/myvibe/<shareId>` на сайте Музыки, как у `ShareVibeMenuItem` оригинала.
    pub fn share_wave(&self, seeds: &[String]) -> Res<String> {
        let v = self.send_raw(self.desktop_req(Method::PUT, "/wave/v1/shares").json(&json!({ "seeds": seeds })))?;
        let id = s(v.get("shareId")).ok_or("в ответе нет shareId")?;
        Ok(format!("https://music.yandex.ru/myvibe/{id}"))
    }

    /// Лайк альбома или исполнителя: `kind` — albums или artists.
    pub fn like_entity(&self, uid: &str, kind: &str, id: &str, remove: bool) -> Res<()> {
        let action = if remove { "remove" } else { "add-multiple" };
        let field = match kind {
            "albums" => "album-ids",
            "playlists" => "playlist-ids",
            _ => "artist-ids",
        };
        self.send(self.req(Method::POST, &format!("/users/{uid}/likes/{kind}/{action}")).form(&[(field, id)]))
            .map(|_| ())
    }

    /// Всё содержимое блока лендинга, как на странице `entities` оригинала: первая страница, 100 карточек.
    pub fn block_entities(&self, id: &str) -> Res<Vec<Card>> {
        Ok(cards(&self.get_raw(&format!("/landing/block/{id}/entities?page=0&pageSize=100"))?))
    }

    /// Подкатегория подкастов (`/non-music/category/<id>/albums`): название и подкасты.
    pub fn nonmusic_category(&self, id: &str) -> Res<(String, Vec<Card>)> {
        let v = self.get_raw(&format!("/non-music/category/{id}/albums"))?;
        let ids: Vec<String> = v.get("albums").and_then(|a| a.as_array()).into_iter().flatten().filter_map(|x| s(Some(x))).collect();
        let mut cards = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(100) {
            let v = self.get("/albums", &[("album-ids", &chunk.join(","))])?;
            cards.extend(v.as_array().into_iter().flatten().filter_map(parse_album).map(|a| album_card(&a)));
        }
        Ok((str_of(&v, "title"), cards))
    }

    /// «Моя полка» (`/collection/shelf` оригинала): недавно прослушанное и отложенное.
    pub fn bookshelf(&self) -> Res<Vec<(String, Vec<Card>)>> {
        ["recently-played", "liked"]
            .iter()
            .map(|part| {
                let v = self.get_raw(&format!("/non-music/bookshelf/{part}"))?;
                let cards = v
                    .get("entities")
                    .and_then(|e| e.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|e| parse_album(e.get("album")?))
                    .map(|a| album_card(&a))
                    .collect();
                Ok((str_of(&v, "title"), cards))
            })
            .collect()
    }

    /// «Новые выпуски» с полки: выпуски из блоков `non-music/new-episodes`.
    pub fn new_episodes(&self) -> Res<(String, Vec<Track>)> {
        let v = self.get_raw("/non-music/new-episodes")?;
        let tracks = v
            .get("blocks")
            .and_then(|b| b.as_array())
            .into_iter()
            .flatten()
            .filter_map(|b| b.get("entities")?.as_array())
            .flatten()
            .filter_map(|e| parse_track(e.get("track")?))
            .collect();
        Ok((str_of(&v, "title"), tracks))
    }

    /// Подборка (`/tag/autumn`): название тега и его плейлисты, как TagPage оригинала —
    /// `tags/{id}/playlist-ids`, затем сами плейлисты `playlists?playlistIds=uid:kind,…`.
    pub fn tag_playlists(&self, id: &str) -> Res<(String, Vec<Card>)> {
        let v = self.get_raw(&format!("/tags/{id}/playlist-ids"))?;
        let title = v.pointer("/tag/name").and_then(|t| t.as_str()).unwrap_or("").to_string();
        let ids: Vec<String> = v
            .get("ids")
            .and_then(|i| i.as_array())
            .into_iter()
            .flatten()
            .filter_map(|x| Some(format!("{}:{}", s(x.get("uid"))?, s(x.get("kind"))?)))
            .collect();
        if ids.is_empty() {
            return Ok((title, Vec::new()));
        }
        let v = self.get_raw(&format!("/playlists?resumeStream=false&playlistIds={}", ids.join(",")))?;
        let cards = v
            .get("playlists")
            .and_then(|p| p.as_array())
            .into_iter()
            .flatten()
            .filter_map(|x| Some(Card { likes: x.get("likesCount").and_then(|l| l.as_u64()), ..playlist_card(&parse_playlist(x)?) }))
            .collect();
        Ok((title, cards))
    }

    /// Вкладки «Смотреть всё» коллекции: block — playlists-liked-and-playlists-created или albums-liked-and-albums-presaved.
    pub fn collection_tabs(&self, block: &str) -> Res<Vec<(String, Vec<Card>)>> {
        let v = self.get_raw(&format!("/landing-blocks/collection/{block}?count=500"))?;
        Ok(if block.starts_with("albums") {
            tabs(&v, "album", parse_album).into_iter().map(|(t, a)| (t, a.iter().map(album_card).collect())).collect()
        } else {
            tabs(&v, "playlist", parse_playlist).into_iter().map(|(t, p)| (t, p.iter().map(playlist_card).collect())).collect()
        })
    }

    /// Вкладки «Мои плейлисты» самими плейлистами: на телефоне их сортируют по дате и названию.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn collection_playlists(&self) -> Res<Vec<(String, Vec<Playlist>)>> {
        let v = self.get_raw("/landing-blocks/collection/playlists-liked-and-playlists-created?count=500")?;
        Ok(tabs(&v, "playlist", parse_playlist))
    }

    /// Все альбомы исполнителя: path — discography-albums (студийные), direct-albums или also-albums (сборники).
    /// От новых к старым: страницы альбомов оригинала всегда просят `sort-by=year` (#91).
    pub fn artist_albums(&self, id: &str, path: &str) -> Res<Vec<Card>> {
        let v = self.get_raw(&format!("/artists/{id}/{path}?page=0&page-size=200&sort-by=year"))?;
        Ok(v.get("albums").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(parse_album).map(|a| album_card(&a)).collect()).unwrap_or_default())
    }

    pub fn label_albums(&self, id: &str, limit: usize, by_popularity: bool) -> Res<Vec<Card>> {
        let page_size = limit.to_string();
        let sort = if by_popularity { "rating" } else { "year" };
        let v = self.get(&format!("/labels/{id}/albums"), &[("page", "0"), ("pageSize", &page_size), ("sortBy", sort), ("sortOrder", "desc")])?;
        Ok(v.get("albums").and_then(Value::as_array).into_iter().flatten().filter_map(parse_album).map(|a| album_card(&a)).collect())
    }

    pub fn label_artists(&self, id: &str, limit: usize) -> Res<Vec<Card>> {
        let page_size = limit.to_string();
        let v = self.get(&format!("/labels/{id}/artists"), &[("page", "0"), ("pageSize", &page_size)])?;
        Ok(v.get("artists").and_then(Value::as_array).into_iter().flatten().filter_map(parse_artist).map(|a| artist_card(&a)).collect())
    }

    pub fn similar_artists(&self, id: &str) -> Res<Vec<Card>> {
        let v = self.get_raw(&format!("/artists/{id}/similar"))?;
        Ok(v.get("similarArtists")
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(parse_artist).map(|a| artist_card(&a)).collect())
            .unwrap_or_default())
    }

    /// Понравившиеся исполнители, как на странице «Исполнители» коллекции.
    pub fn liked_artists(&self, uid: &str) -> Res<Vec<Artist>> {
        let mut out = Vec::new();
        for page in 0..10 {
            let v = self.get_raw(&format!("/users/{uid}/likes/artists/page?page={page}&pageSize=100"))?;
            let batch: Vec<Artist> = v.get("artists").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(parse_artist).collect()).unwrap_or_default();
            let n = batch.len();
            out.extend(batch);
            if n < 100 {
                break;
            }
        }
        Ok(out)
    }

    /// Понравившиеся плейлисты как цели: playlist:UID:KIND.
    pub fn liked_playlist_keys(&self, uid: &str) -> Res<Vec<String>> {
        let v = self.get(&format!("/users/{uid}/likes/playlists"), &[])?;
        Ok(v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| {
                        let p = x.get("playlist")?;
                        Some(format!("playlist:{}:{}", s(p.get("uid")).or_else(|| s(p.pointer("/owner/uid")))?, s(p.get("kind"))?))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn liked_album_ids(&self, uid: &str) -> Res<Vec<String>> {
        let v = self.get(&format!("/users/{uid}/likes/albums"), &[])?;
        Ok(v.as_array().map(|a| a.iter().filter_map(|x| s(x.get("id"))).collect()).unwrap_or_default())
    }

    /// Колесо вайбов для играющей волны: по ней сервер решает, нужны ли «Назад к привычному»
    /// и «Встряхнуть», как `wheelNew({context})` оригинала. Пустые `seeds` — без контекста.
    pub fn wheel(&self, seeds: &[String]) -> Res<Vec<WheelItem>> {
        let body = if seeds.is_empty() { json!({}) } else { json!({ "context": { "type": "WAVE", "data": { "seeds": seeds } } }) };
        let (status, text) = self.send_text(self.desktop_req(Method::POST, "/wheel/new").json(&body))?;
        if !status.is_success() {
            return Err(format!("HTTP {status}: {}", short(&text)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let v = v.get("result").cloned().unwrap_or(v);
        Ok(v.get("items")
            .and_then(|i| i.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|it| {
                        let d = it.get("data")?;
                        Some(WheelItem {
                            name: d.pointer("/wave/name")?.as_str()?.to_string(),
                            description: str_of(it, "description"),
                            cover: d.pointer("/agent/cover/uri").and_then(|u| u.as_str()).map(String::from),
                            round: d.pointer("/agent/entity/type").and_then(|t| t.as_str()) == Some("artist"),
                            control_accent: it.get("style").and_then(Value::as_str) == Some("CONTROL_ACCENT"),
                            color: hex_color(d.pointer("/agent/cover/color")),
                            seeds: d
                                .pointer("/wave/seeds")
                                .and_then(|s| s.as_array())
                                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                                .unwrap_or_default(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Похожие треки, как в блоке под плеером телефона.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn similar_tracks(&self, track_id: &str) -> Res<Vec<Track>> {
        let v = self.get(&format!("/tracks/{track_id}/similar"), &[])?;
        Ok(v.get("similarTracks").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(parse_track).collect()).unwrap_or_default())
    }

    /// Исполнитель и сколько человек слушали его за месяц.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn artist_brief(&self, id: &str) -> Res<(Artist, Option<u64>)> {
        let info = self.get_raw(&format!("/artists/{id}/brief-info"))?;
        let a = info.get("artist").and_then(parse_artist).ok_or("нет данных об исполнителе")?;
        Ok((a, info.pointer("/stats/lastMonthListeners").and_then(|x| x.as_u64())))
    }

    pub fn pins(&self) -> Res<Vec<Pin>> {
        let v = self.get("/pins", &[])?;
        Ok(v.get("pins").and_then(|p| p.as_array()).map(|a| a.iter().filter_map(parse_pin).collect()).unwrap_or_default())
    }

    pub fn tracks(&self, ids: &[String]) -> Res<Vec<Track>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(250) {
            let v = self.send(self.req(Method::POST, "/tracks").form(&[("track-ids", chunk.join(","))]))?;
            if let Some(a) = v.as_array() {
                out.extend(a.iter().filter_map(parse_track));
            }
        }
        Ok(out)
    }

    // ---------- волна ----------

    fn session_req(&self, path: &str, body: &Value) -> Res<Value> {
        let mut rb = self.desktop_req(Method::POST, path).json(body);
        if LESS_AI.load(std::sync::atomic::Ordering::Relaxed) {
            rb = rb.header("X-Yandex-Music-AI-Content-Rate", "reduced");
        }
        self.send_raw(rb)
    }

    /// Треки волны через сессию ротора, как у оригинала.
    ///
    /// `Session::Next` — следующий пакет: в `queue` уходят трек, на котором сменился трек, и
    /// тот, что заиграл после него, а с ними отложенные фидбеки (пропуск, дослушал), чтобы
    /// сервер подбирал треки уже с их учётом. `Session::Clone` — продолжение волны после
    /// перезапуска: сервер заводит новую сессию с историей старой. Если сессия истекла или
    /// её нет, начинается новая.
    pub fn wave_session(&self, station: &str, session: WaveSession, queue: &[String], feedbacks: &[Value]) -> Res<Batch> {
        match &session {
            WaveSession::Next(id) => {
                let mut body = json!({ "queue": queue });
                if !feedbacks.is_empty() {
                    body["feedbacks"] = json!(feedbacks);
                }
                match self.session_req(&format!("/rotor/session/{id}/tracks"), &body) {
                    Ok(v) => return parse_batch(&v, id.to_string()),
                    Err(e) => crate::config::log(format!("сессия {id}: {e}, начинаем новую")),
                }
            }
            WaveSession::Clone(id) => {
                let mut body = json!({
                    "queue": queue,
                    "includeTracksInResponse": true,
                    "includeWaveModel": true,
                    "interactive": false,
                });
                if !allow_explicit() {
                    body["allowExplicit"] = json!(false);
                }
                match self.session_req(&format!("/rotor/session/{id}/clone"), &body) {
                    Ok(v) => {
                        let id = str_of(&v, "radioSessionId");
                        return parse_batch(&v, id);
                    }
                    Err(e) => crate::config::log(format!("сессия {id}: {e}, начинаем новую")),
                }
            }
            WaveSession::New | WaveSession::Tuned(_) => {}
        }
        let mut seeds = vec![station.to_string()];
        if station == WAVE {
            match session {
                WaveSession::Tuned(settings) => seeds.extend(settings.into_iter().filter(|s| !s.is_empty())),
                _ => seeds.extend(self.wave_settings()),
            }
        }
        let mut body = json!({
            "seeds": seeds,
            "includeTracksInResponse": true,
            "includeWaveModel": true,
            "interactive": true,
        });
        if !allow_explicit() {
            body["allowExplicit"] = json!(false);
        }
        let v = self.session_req("/rotor/session/new", &body)?;
        let id = str_of(&v, "radioSessionId");
        parse_batch(&v, id)
    }

    /// История прослушиваний: оригинал шлёт её при каждой смене трека. Без неё сервер не знает,
    /// что звучало, и рекомендации (волна в том числе) не подстраиваются под вкус.
    pub fn plays(&self, uid: &str, play: &Value) -> Res<()> {
        let now = iso_now();
        let rb = self
            .desktop_req(Method::POST, "/plays")
            .header("X-Yandex-Music-Multi-Auth-User-Id", uid)
            .query(&[("clientNow", now.as_str())])
            .json(&json!({ "plays": [play] }));
        let (status, text) = self.send_text(rb)?;
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("HTTP {status}: {}", short(&text)))
        }
    }

    /// Настройки «Моей волны» («По характеру», «Под настроение», «По языку»), выбранные в любом
    /// клиенте: seeds `setting…` последней волны, если это была «Моя волна».
    pub fn wave_settings(&self) -> Vec<String> {
        let v = match self.get("/rotor/wave/last", &[]) {
            Ok(v) => v,
            Err(e) => {
                crate::config::log(format!("rotor/wave/last: {e}"));
                return Vec::new();
            }
        };
        let seeds: Vec<&str> = v
            .get("seeds")
            .and_then(|s| s.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default();
        let (settings, rest): (Vec<&str>, Vec<&str>) = seeds.into_iter().partition(|s| s.starts_with("setting"));
        if rest == [WAVE] {
            settings.into_iter().map(String::from).collect()
        } else {
            Vec::new()
        }
    }

    /// Подпись и название последней волны аккаунта («Моя волна под занятие», «В дороге»), если
    /// это волна по `station`. Оригинал берёт их отсюда же (`getLastVibe`); станция — первый сид.
    pub fn wave_title(&self, station: &str) -> Option<(String, String)> {
        let v = match self.get("/rotor/wave/last", &[]) {
            Ok(v) => v,
            Err(e) => {
                crate::config::log(format!("rotor/wave/last: {e}"));
                return None;
            }
        };
        let name = str_of(&v, "name");
        (v.pointer("/seeds/0").and_then(|s| s.as_str()) == Some(station) && !name.is_empty())
            .then(|| (str_of(&v, "description"), name))
    }

    /// Какие настройки есть у «Моей волны»: названия, картинки и seeds приходят с сервера.
    /// Первая группа — «Под занятие»: у её вариантов seed — станция `activity:…`.
    pub fn wave_setting_groups(&self) -> Res<Vec<WaveSettingGroup>> {
        let v = self.get("/rotor/wave/settings", &[])?;
        let all = v.get("settingRestrictions").ok_or("нет settingRestrictions")?;
        let activities: Vec<WaveSettingOption> = v
            .get("blocks")
            .and_then(|b| b.as_array())
            .into_iter()
            .flatten()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("contexts"))
            .filter_map(|b| b.get("items")?.as_array())
            .flatten()
            .filter_map(|it| {
                Some(WaveSettingOption {
                    name: str_of(it, "name"),
                    seed: format!("{}:{}", it.pointer("/id/type")?.as_str()?, it.pointer("/id/tag")?.as_str()?),
                    image: it.get("fullImageUrl").and_then(|u| u.as_str()).map(|u| pic(u, 48)),
                    any: false,
                })
            })
            .collect();
        let activity = (!activities.is_empty()).then(|| WaveSettingGroup { name: "Под занятие".into(), options: activities });
        let groups = activity.into_iter().chain(["diversity", "moodEnergy", "language"]
            .iter()
            .filter_map(|key| all.get(*key))
            .map(|g| WaveSettingGroup {
                name: str_of(g, "name"),
                options: g
                    .get("possibleValues")
                    .and_then(|a| a.as_array())
                    .map(|a| a.iter().map(|o| WaveSettingOption {
                        name: str_of(o, "name"),
                        seed: str_of(o, "serializedSeed"),
                        image: o.get("imageUrl").and_then(|u| u.as_str()).map(String::from),
                        any: o.get("unspecified").and_then(|u| u.as_bool()).unwrap_or(false),
                    }).collect())
                    .unwrap_or_default(),
            }))
            .collect();
        Ok(groups)
    }

    /// Отправить фидбек сессии (тело из [`session_event`]).
    pub fn session_feedback(&self, session: &str, body: &Value) -> Res<()> {
        self.session_req(&format!("/rotor/session/{session}/feedback/"), body).map(|_| ())
    }

    /// Фидбек станции: radioStarted / trackStarted / trackFinished / skip.
    pub fn feedback(&self, station: &str, kind: &str, track: Option<&str>, played: Option<f64>, batch_id: &str, from: &str) -> Res<()> {
        let mut body = json!({ "type": kind, "timestamp": now().as_secs_f64() });
        if kind == "radioStarted" {
            body["from"] = json!(from);
        }
        if let Some(t) = track {
            body["trackId"] = json!(t);
        }
        if let Some(p) = played {
            body["totalPlayedSeconds"] = json!(p);
        }
        let mut rb = self.req(Method::POST, &format!("/rotor/station/{station}/feedback")).json(&body);
        if !batch_id.is_empty() {
            rb = rb.query(&[("batch-id", batch_id)]);
        }
        self.send(rb).map(|_| ())
    }

    // ---------- лайки ----------

    pub fn liked_ids(&self, uid: &str) -> Res<Vec<String>> {
        let v = self.get(&format!("/users/{uid}/likes/tracks"), &[])?;
        Ok(v.pointer("/library/tracks")
            .and_then(|t| t.as_array())
            .map(|a| a.iter().filter_map(|x| s(x.get("id"))).collect())
            .unwrap_or_default())
    }

    pub fn liked_tracks(&self, uid: &str) -> Res<Vec<Track>> {
        let ids = self.liked_ids(uid)?;
        let mut tracks = self.tracks(&ids)?;
        let pos: std::collections::HashMap<&str, usize> = ids.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
        tracks.sort_by_key(|t| pos.get(t.id.as_str()).copied().unwrap_or(usize::MAX));
        Ok(tracks)
    }

    pub fn like(&self, uid: &str, track_full_id: &str, remove: bool) -> Res<()> {
        let action = if remove { "remove" } else { "add-multiple" };
        self.send(self.req(Method::POST, &format!("/users/{uid}/likes/tracks/{action}")).form(&[("track-ids", track_full_id)]))
            .map(|_| ())
    }

    pub fn dislike(&self, uid: &str, track_full_id: &str, remove: bool) -> Res<()> {
        let action = if remove { "remove" } else { "add-multiple" };
        self.send(
            self.req(Method::POST, &format!("/users/{uid}/dislikes/tracks/{action}"))
                .form(&[("track-ids", track_full_id)]),
        )
        .map(|v| crate::config::log(format!("dislike {action} {track_full_id}: {v}")))
    }

    pub fn dislike_artist(&self, uid: &str, id: &str, remove: bool) -> Res<()> {
        let action = if remove { "remove" } else { "add-multiple" };
        self.send(self.req(Method::POST, &format!("/users/{uid}/dislikes/artists/{action}")).form(&[("artist-ids", id)]))
            .map(|_| ())
    }

    /// Исполнители с дизлайком, новые сверху.
    pub fn disliked_artists(&self, uid: &str) -> Res<Vec<Artist>> {
        let v = self.get(&format!("/users/{uid}/dislikes/artists"), &[("with-timestamps", "false")])?;
        Ok(v.as_array()
            .map(|a| a.iter().filter_map(|x| parse_artist(x.get("artist").unwrap_or(x))).collect())
            .unwrap_or_default())
    }

    pub fn disliked_ids(&self, uid: &str) -> Res<Vec<String>> {
        let v = self.get(&format!("/users/{uid}/dislikes/tracks"), &[])?;
        Ok(v.pointer("/library/tracks")
            .and_then(|t| t.as_array())
            .map(|a| a.iter().filter_map(|x| s(x.get("id"))).collect())
            .unwrap_or_default())
    }

    // ---------- каталог ----------

    pub fn search(&self, text: &str, kind: &str) -> Res<Search> {
        let v = self.get("/search", &[("text", text), ("type", kind), ("page", "0"), ("nocorrect", "false")])?;
        Ok(Search {
            tracks: results(&v, "tracks", parse_track),
            artists: results(&v, "artists", parse_artist),
            albums: results(&v, "albums", parse_album),
            playlists: results(&v, "playlists", parse_playlist),
        })
    }

    /// «Знакомое вам» у исполнителя: сначала треки из коллекции, потом слышанные в Моей волне.
    pub fn artist_familiar(&self, id: &str) -> Res<Vec<Track>> {
        let v = self.get_raw(&format!("/artists/{id}/familiar-you?waveTracksLimit=100&collectionTracksLimit=100&collectionAlbumsLimit=20"))?;
        let mut seen = std::collections::HashSet::new();
        let tracks = ["/collection/tracks", "/wave/tracks"]
            .iter()
            .filter_map(|p| v.pointer(p).and_then(|t| t.as_array()))
            .flatten()
            .filter_map(|x| parse_track(x.get("track").unwrap_or(x)))
            .filter(|t| seen.insert(t.id.clone()))
            .collect();
        Ok(tracks)
    }

    pub fn artist_tracks(&self, id: &str) -> Res<Vec<Track>> {
        artist_track_pages(|page| {
            self.get(&format!("/artists/{id}/tracks"), &[("page", &page.to_string()), ("page-size", "100")])
        })
    }

    pub fn album(&self, id: &str) -> Res<(Album, Vec<Track>)> {
        let v = self.get(&format!("/albums/{id}/with-tracks"), &[])?;
        let album = parse_album(&v).ok_or("нет данных об альбоме")?;
        Ok((album, album_tracks(&v)))
    }

    pub fn playlist(&self, uid: &str, kind: &str) -> Res<(Playlist, Vec<Track>)> {
        let v = self.get(&format!("/users/{uid}/playlists/{kind}"), &[])?;
        let pl = parse_playlist(&v).ok_or("нет данных о плейлисте")?;
        let items = v.get("tracks").and_then(|t| t.as_array()).cloned().unwrap_or_default();
        let revision = v.get("revision").and_then(Value::as_u64);
        let mut tracks: Vec<Track> = items.iter().enumerate().filter_map(|(index, i)| Some(playlist_entry_track(i, parse_track(i.get("track")?)?, revision, index))).collect();
        if tracks.is_empty() && !items.is_empty() {
            let ids: Vec<String> = items.iter().filter_map(|i| s(i.get("id"))).collect();
            let found: std::collections::HashMap<_, _> = self.tracks(&ids)?.into_iter().map(|t| (t.id.clone(), t)).collect();
            tracks = items.iter().enumerate().filter_map(|(index, item)| {
                let track = found.get(&s(item.get("id"))?)?;
                Some(playlist_entry_track(item, track.clone(), revision, index))
            }).collect();
        }
        Ok((pl, tracks))
    }

    pub fn playlists(&self, uid: &str) -> Res<Vec<Playlist>> {
        let v = self.get(&format!("/users/{uid}/playlists/list"), &[])?;
        Ok(v.as_array().map(|a| a.iter().filter_map(parse_playlist).collect()).unwrap_or_default())
    }

    /// Какие из плейлистов `kinds` уже содержат трек: так оригинал ставит галочки в меню.
    pub fn playlists_with_track(&self, uid: &str, kinds: &[String], track_id: &str) -> Res<Vec<String>> {
        let v = self.get(&format!("/users/{uid}/playlists"), &[("kinds", kinds.join(",").as_str()), ("rich-tracks", "false")])?;
        let has = |p: &&Value| {
            p.get("tracks").and_then(Value::as_array).is_some_and(|ts| ts.iter().any(|t| s(t.get("id")).as_deref() == Some(track_id)))
        };
        Ok(v.as_array().map(|a| a.iter().filter(has).filter_map(|p| s(p.get("kind"))).collect()).unwrap_or_default())
    }

    pub fn create_playlist(&self, uid: &str, title: &str) -> Res<Playlist> {
        let v = self.send(
            self.req(Method::POST, &format!("/users/{uid}/playlists/create"))
                .form(&[("title", title), ("visibility", "private")]),
        )?;
        parse_playlist(&v).ok_or_else(|| "Яндекс не вернул новый плейлист".into())
    }

    /// Добавляет треки в начало плейлиста или в конец (`ADD_TO_END`) одним запросом.
    /// Ревизию берём свежую, иначе API отвечает 412.
    pub fn add_to_playlist(&self, uid: &str, kind: &str, tracks: &[Track]) -> Res<()> {
        let v = self.get(&format!("/users/{uid}/playlists/{kind}"), &[])?;
        let revision = v.get("revision").and_then(|r| r.as_u64()).unwrap_or(1).to_string();
        let items: Vec<_> = tracks
            .iter()
            .map(|t| {
                let mut item = json!({ "id": t.id });
                if let Some(a) = &t.album_id {
                    item["albumId"] = json!(a);
                }
                item
            })
            .collect();
        let at = if ADD_TO_END.load(std::sync::atomic::Ordering::Relaxed) {
            v.get("trackCount").and_then(|n| n.as_u64()).unwrap_or(0)
        } else {
            0
        };
        let diff = json!([{ "op": "insert", "at": at, "tracks": items }]).to_string();
        self.send(
            self.req(Method::POST, &format!("/users/{uid}/playlists/{kind}/change-relative"))
                .form(&[("kind", kind), ("revision", revision.as_str()), ("diff", diff.as_str())]),
        )
        .map(|_| ())
    }

    /// Индекс и ревизия должны относиться к одному снимку плейлиста.
    pub fn remove_from_playlist(&self, uid: &str, kind: &str, t: &Track, first_match: bool) -> Res<()> {
        let v = self.get(&format!("/users/{uid}/playlists/{kind}"), &[])?;
        let revision = v.get("revision").and_then(Value::as_u64).ok_or("нет ревизии плейлиста")?.to_string();
        let at = playlist_remove_index(&v, t, first_match)?;
        let mut item = json!({ "id": t.id });
        if let Some(a) = s(v.pointer(&format!("/tracks/{at}/albumId"))).or_else(|| t.album_id.clone()) {
            item["albumId"] = json!(a);
        }
        let diff = json!([{ "op": "delete", "from": at, "to": at + 1, "tracks": [item] }]).to_string();
        self.send(
            self.req(Method::POST, &format!("/users/{uid}/playlists/{kind}/change-relative"))
                .form(&[("kind", kind), ("revision", revision.as_str()), ("diff", diff.as_str())]),
        )
        .map(|_| ())
    }

    /// Название (`name`) или описание (`description`) плейлиста.
    pub fn set_playlist_field(&self, uid: &str, kind: &str, field: &str, value: &str) -> Res<()> {
        // В строке запроса описание длиннее ~800 букв сервер отбивает с 431, в форме длина не ограничена.
        self.send(self.req(Method::POST, &format!("/users/{uid}/playlists/{kind}/{field}")).form(&[("value", value)])).map(|_| ())
    }

    pub fn delete_playlist(&self, uid: &str, kind: &str) -> Res<()> {
        self.send(self.req(Method::POST, &format!("/users/{uid}/playlists/{kind}/delete"))).map(|_| ())
    }

    /// Загружает обложку (поле формы `image`, как у оригинала), возвращает адрес новой.
    pub fn upload_playlist_cover(&self, uid: &str, kind: &str, file: &str, bytes: Vec<u8>) -> Res<String> {
        let boundary = format!("----yml{:x}", now().as_nanos());
        let mime = if file.to_lowercase().ends_with(".png") { "image/png" } else { "image/jpeg" };
        let name = file.rsplit(['\\', '/']).next().unwrap_or("cover.jpg").replace('"', "");
        let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{name}\"\r\nContent-Type: {mime}\r\n\r\n").into_bytes();
        body.extend(bytes);
        body.extend(format!("\r\n--{boundary}--\r\n").into_bytes());
        let v = self.send(
            self.req(Method::POST, &format!("/users/{uid}/playlists/{kind}/cover/upload"))
                .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
                .body(body),
        )?;
        Ok(v.pointer("/cover/uri").and_then(|u| u.as_str()).unwrap_or("").to_string())
    }

    pub fn lyrics(&self, track_id: &str) -> Res<Lyrics> {
        let mut out = Lyrics::default();
        for format in ["LRC", "TEXT"] {
            let ts = now().as_secs().to_string();
            let sg = sign(&format!("{track_id}{ts}"))?;
            let v = match self.get(&format!("/tracks/{track_id}/lyrics"), &[("format", format), ("timeStamp", &ts), ("sign", &sg)]) {
                Ok(v) => v,
                // Синхронного текста нет у многих треков — тогда берётся обычный.
                Err(_) if format == "LRC" => continue,
                // 404 — у трека нет текста вообще: это не ошибка, показываем пустой.
                Err(e) if e.starts_with("HTTP 404") => return Ok(out),
                Err(e) => return Err(e),
            };
            let url = v.get("downloadUrl").and_then(|u| u.as_str()).ok_or("нет ссылки на текст")?;
            let (status, text) = self.send_text(self.http.get(url))?;
            if !status.is_success() {
                return Err(format!("текст: HTTP {status}"));
            }
            out.writers = v
                .get("writers")
                .and_then(|w| w.as_array())
                .map(|w| w.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            out.source = v.pointer("/major/prettyName").and_then(|m| m.as_str()).unwrap_or("").to_string();
            if format == "LRC" {
                out.synced = parse_lrc(&text);
                if !out.synced.is_empty() {
                    return Ok(out);
                }
            } else {
                out.text = text.lines().map(|l| l.trim_end().to_string()).collect();
            }
        }
        Ok(out)
    }

    /// Участники записи для окна «О треке».
    pub fn track_credits(&self, id: &str) -> Res<Vec<(String, String)>> {
        Ok(parse_credits(&self.get(&format!("/tracks/{id}/credits"), &[])?))
    }

    /// `tracks/{id}:{albumId}/full-info` (без альбома — `tracks/{id}/full-info`): описание
    /// и альбом выпуска или главы.
    pub fn track_full_info(&self, id: &str, album: Option<&str>) -> Res<TrackInfo> {
        let path = match album {
            Some(a) => format!("/tracks/{id}:{a}/full-info"),
            None => format!("/tracks/{id}/full-info"),
        };
        let v = self.get(&path, &[])?;
        let t = v.get("track").unwrap_or(&v);
        let album = t.pointer("/albums/0");
        Ok(TrackInfo {
            short_description: str_of(t, "shortDescription"),
            album_id: album.and_then(|a| s(a.get("id"))),
            album_title: album.map(|a| str_of(a, "title")).unwrap_or_default(),
        })
    }

    /// Описание выпуска (`tracks/{id}/supplement`), текстом.
    pub fn track_supplement(&self, id: &str) -> Res<String> {
        let v = self.get(&format!("/tracks/{id}/supplement"), &[])?;
        Ok(plain_text(&str_of(&v, "description")))
    }

    // ---------- аудио ----------

    pub(crate) fn stream_url(&self, track_id: &str, quality: u8) -> Res<StreamUrl> {
        if quality == 0 {
            match self.flac_stream(track_id) {
                Ok(Some(link)) => return Ok(link),
                Ok(None) => {}
                Err(e) => crate::config::log(format!("FLAC {track_id}: {e}")),
            }
        }
        self.lossy_stream(track_id, quality)
    }

    /// Прямая ссылка на аудио и его формат («MP3 320»): сначала download-info (mp3 до 320),
    /// потом get-file-info. Для докачки с середины — [`Self::stream_again`]: подпись живёт
    /// недолго, но вариант файла остаётся тот, с которого загрузка началась.
    pub(crate) fn lossy_stream(&self, track_id: &str, quality: u8) -> Res<StreamUrl> {
        match self.stream_url_legacy(track_id, quality) {
            Ok(u) => Ok(u),
            Err(e1) => self
                .file_info(track_id, "nq", "mp3,aac,he-aac")
                .map(|(codec, url)| StreamUrl {
                    format: codec.replace("he-", "HE-").to_uppercase(),
                    url,
                    again: Again::File { quality: "nq", codec },
                })
                .map_err(|e2| format!("download-info: {e1}; get-file-info: {e2}")),
        }
    }

    /// Новая подпись того же файла, что у `link`. Качество из настроек здесь не читается:
    /// пока трек качался, его могли сменить, и продолжение с середины другого файла
    /// сломало бы уже скачанное.
    pub fn stream_again(&self, track_id: &str, link: &StreamUrl) -> Res<String> {
        match &link.again {
            Again::Variant(key) => {
                let v = self.get(&format!("/tracks/{track_id}/download-info"), &[])?;
                let arr = v.as_array().ok_or("пустой download-info")?;
                let pick = find_variant(arr, key).ok_or("вариант файла больше не отдаётся")?;
                let info_url = pick.get("downloadInfoUrl").and_then(|u| u.as_str()).ok_or("нет downloadInfoUrl")?;
                self.mp3_from_info(info_url)
            }
            Again::File { quality, codec } => {
                if codec.is_empty() { return Err("неизвестен кодек исходного файла".into()); }
                let (got, url) = self.file_info(track_id, quality, codec)?;
                if !got.eq_ignore_ascii_case(codec) {
                    return Err(format!("докачка получила кодек {got}"));
                }
                Ok(url)
            }
        }
    }

    /// Lossless без шифрования есть только как FLAC в MP4. None — у трека нет FLAC.
    pub fn flac_url(&self, track_id: &str) -> Res<Option<String>> {
        Ok(self.flac_stream(track_id)?.map(|stream| stream.url))
    }

    fn flac_stream(&self, track_id: &str) -> Res<Option<StreamUrl>> {
        let (codec, url) = self.file_info(track_id, "lossless", "flac-mp4,flac")?;
        Ok(matches!(codec.as_str(), "flac-mp4" | "flac").then(|| StreamUrl {
            url, format: "FLAC".into(), again: Again::File { quality: "lossless", codec },
        }))
    }

    fn stream_url_legacy(&self, track_id: &str, quality: u8) -> Res<StreamUrl> {
        let v = self.get(&format!("/tracks/{track_id}/download-info"), &[])?;
        let arr = v.as_array().ok_or("пустой download-info")?;
        let pick = pick_variant(arr, quality).ok_or("нет вариантов загрузки")?;
        let key = variant_key(pick);
        let codec = key.codec.to_uppercase();
        let format = match key.bitrate {
            0 => codec,
            kbps => format!("{codec} {kbps}"),
        };
        let info_url = pick.get("downloadInfoUrl").and_then(|u| u.as_str()).ok_or("нет downloadInfoUrl")?;
        Ok(StreamUrl { url: self.mp3_from_info(info_url)?, format, again: Again::Variant(key) })
    }

    /// XML одного варианта download-info → прямая ссылка.
    fn mp3_from_info(&self, info_url: &str) -> Res<String> {
        if !reqwest::Url::parse(info_url).is_ok_and(|u| token_allowed(&u)) {
            return Err("download-info: адрес не на сервере Яндекса".into());
        }
        let (status, xml) = self.send_text(self.req(Method::GET, info_url))?;
        if !status.is_success() {
            return Err(format!("download-info HTTP {status}"));
        }
        direct_mp3(&xml)
    }

    /// Кодек и ссылка из get-file-info.
    fn file_info(&self, track_id: &str, quality: &str, codecs: &str) -> Res<(String, String)> {
        let ts = now().as_secs().to_string();
        let transports = "raw";
        let mut sg = sign(&format!("{ts}{track_id}{quality}{codecs}{transports}").replace(',', ""))?;
        sg.pop();
        let v = self.get(
            "/get-file-info",
            &[
                ("ts", ts.as_str()),
                ("trackId", track_id),
                ("quality", quality),
                ("codecs", codecs),
                ("transports", transports),
                ("sign", sg.as_str()),
            ],
        )?;
        let di = v.get("downloadInfo").ok_or("нет downloadInfo")?;
        let url = di
            .get("url")
            .and_then(|u| u.as_str())
            .or_else(|| di.get("urls")?.get(0)?.as_str())
            .ok_or("нет url в downloadInfo")?;
        Ok((str_of(di, "codec"), url.to_string()))
    }

    pub(crate) fn matches_saved_audio(&self, url: &str, file: &mut std::fs::File, stop: &std::sync::atomic::AtomicBool) -> std::io::Result<bool> {
        check_download(stop)?;
        let response = self.http.get(url).send().and_then(|r| r.error_for_status()).map_err(std::io::Error::other)?;
        let length = response.content_length();
        let etag = response.headers().get(reqwest::header::ETAG).and_then(|h| h.to_str().ok())
            .and_then(|v| v.strip_prefix('"')?.strip_suffix('"')).map(str::to_owned);
        same_saved_audio(file, response, length, etag.as_deref(), stop)
    }

    /// Скачать файл потоком на диск, без чтения целиком в память. Ссылки уже подписаны — без токена.
    /// Поднятый `stop` прерывает загрузку на следующем куске.
    pub fn download_to(&self, url: &str, path: &std::path::Path, stop: &std::sync::atomic::AtomicBool) -> Res<u64> {
        use std::io::{Read as _, Write as _};
        let mut resp = self.http.get(url).send().map_err(|e| format!("сеть: {}", crate::config::chain(&e)))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let expected = resp.content_length();
        let mut f = std::fs::File::create(path).map_err(|e| format!("файл: {e}"))?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut n = 0u64;
        loop {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            let k = resp.read(&mut buf).map_err(|e| format!("загрузка прервалась: {e}"))?;
            if k == 0 {
                break;
            }
            f.write_all(&buf[..k]).map_err(|e| format!("файл: {e}"))?;
            n += k as u64;
        }
        f.sync_all().map_err(|e| format!("файл: {e}"))?;
        if expected.is_some_and(|e| e != n) {
            return Err(format!("загрузка оборвалась: {n} из {} байт", expected.unwrap_or(0)));
        }
        Ok(n)
    }

    /// Скачать файл целиком (аудио, обложка). Ссылки уже подписаны — без токена.
    /// Ответ без чтения тела: трек дальше качается по кусочкам.
    /// Аудио с байта `from`. Соединение живёт не дольше `STREAM_TIMEOUT`: зависшее
    /// загрузчик переоткроет с того места, где оборвалось.
    pub fn open_from(&self, url: &str, from: u64) -> Res<reqwest::blocking::Response> {
        let mut req = self.http.get(url).header(reqwest::header::ACCEPT_ENCODING, "identity").timeout(STREAM_TIMEOUT);
        if from > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={from}-"));
        }
        let resp = req.send().map_err(|e| format!("сеть: {}", crate::config::chain(&e)))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        if from > 0 && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err("сервер не отдаёт файл с середины".into());
        }
        Ok(resp)
    }

    pub fn fetch_bytes(&self, url: &str) -> Res<Vec<u8>> {
        let resp = self.http.get(url).send().map_err(|e| format!("сеть: {}", crate::config::chain(&e)))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.bytes().map(|b| b.to_vec()).map_err(|e| format!("сеть: {}", crate::config::chain(&e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liked_waves_are_keyed_by_sorted_unique_seeds() {
        let v = serde_json::json!({ "values": { "likedWaves": { "info": { "revision": 7 }, "values": { "liked": [
            { "seeds": ["genre:rock"], "timestamp": "2026-11-01T00:00:00Z" },
            { "seeds": ["mood:calm", "activity:road-trip", "mood:calm"], "timestamp": "2026-11-02T00:00:00Z" },
            { "timestamp": "2026-11-03T00:00:00Z" }
        ] } } } });
        let keys = parse_liked_waves(&v).unwrap();
        assert_eq!(keys.len(), 2);
        assert!(keys.contains("genre:rock"));
        assert!(keys.contains("activity:road-trip,mood:calm"));
        assert_eq!(wave_key(&["mood:calm".into(), "activity:road-trip".into()]), "activity:road-trip,mood:calm");
        assert!(parse_liked_waves(&serde_json::json!({ "values": {} })).is_none());
    }

    #[test]
    fn experiments_on_are_those_in_group_on() {
        let v = serde_json::json!({
            "WebNextWaveLikesAndShares": { "group": "on", "value": { "title": "on" } },
            "WebNextVibeDescription": { "group": "default", "value": { "title": "default" } },
            "WebNextOther": { "value": { "title": "on" } }
        });
        let on = experiments_on(&v);
        assert!(on.contains("WebNextWaveLikesAndShares"));
        assert_eq!(on.len(), 1);
        assert!(experiments_on(&serde_json::json!([])).is_empty());
    }

    #[test]
    fn album_label_link_requires_a_numeric_id() {
        let mut data = serde_json::json!({
            "id": 1, "title": "Album", "labels": [{"id": 12, "name": "Label"}]
        });
        for (id, expected) in [
            (serde_json::json!(12), Some(12)),
            (serde_json::json!("12"), Some(12)),
            (Value::Null, None),
            (serde_json::json!(0), None),
            (serde_json::json!("12/other"), None),
        ] {
            data["labels"][0]["id"] = id;
            let album = parse_album(&data).unwrap();
            assert_eq!(album.label, "Label");
            assert_eq!(album.label_id.map(NonZeroU64::get), expected);
        }
    }

    #[test]
    fn lrc() {
        let l = parse_lrc("[00:04.64] Uh, check\n[00:05.99] \n[01:15.26] Are you listening?\n[01:20.00]");
        assert_eq!(l.len(), 3);
        assert!((l[2].from - 75.26).abs() < 0.01);
        assert_eq!(l[2].to, Some(80.0));
        assert_eq!(l[0].to, Some(5.99));
        assert_eq!(l[1].text, "");
    }

    #[test]
    fn decomposed_artist() {
        let t = parse_track(&json!({"id": 1, "title": "A", "artists": [
            {"id": 3, "name": "A & B", "decomposed": [{"id": 9, "name": "без разделителя"}, " & ", {"id": 4, "name": "B"}, ", "]},
            {"id": 5, "name": "C"}
        ]})).unwrap();
        assert_eq!(t.artists, "A & B, C");
        let parts: Vec<&str> = t.artist_list[0].decomposed.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(parts, ["B"]);
        assert!(t.artist_list[1].decomposed.is_empty());
    }

    #[test]
    fn pic_size() {
        assert_eq!(pic("avatars.yandex.net/a/%%", 200), "https://avatars.yandex.net/a/200x200");
        let promo = "avatars.yandex.net/get-music-feed-promotion/1/a-landing.image/%%";
        assert_eq!(pic(promo, 356), "https://avatars.yandex.net/get-music-feed-promotion/1/a-landing.image/400x400");
        assert_eq!(pic(promo, 445), "https://avatars.yandex.net/get-music-feed-promotion/1/a-landing.image/800x800");
    }

    #[test]
    fn credits_and_html() {
        let v = json!({"credits": [
            {"title": "Исполнитель", "value": "почтисчастье"},
            {"title": "Автор музыки", "value": ""},
            {"title": "Лейбл", "value": "Свет и Тени"}]});
        assert_eq!(
            parse_credits(&v),
            vec![("Исполнитель".to_string(), "почтисчастье".to_string()), ("Лейбл".to_string(), "Свет и Тени".to_string())]
        );
        assert!(parse_credits(&json!({})).is_empty());
        assert_eq!(plain_text("<p>Гость &laquo;А&raquo;</p><p>Ведущие: <b>Б</b> &amp; В<br/>Слушайте</p>"), "Гость «А»\nВедущие: Б & В\nСлушайте");
        assert_eq!(plain_text("просто текст"), "просто текст");
    }

    #[test]
    fn album_disks() {
        let disks = |v: Value| album_tracks(&v).iter().map(|t| t.disk).collect::<Vec<_>>();
        let t = |id: u32, vol: u32| json!({"id": id, "title": "t", "albums": [{"id": 1, "trackPosition": {"volume": vol, "index": 1}}]});
        // Один том — без заголовков.
        assert_eq!(disks(json!({"volumes": [[t(1, 1), t(2, 1)]]})), vec![None, None]);
        assert_eq!(disks(json!({"volumes": [[t(1, 1), t(2, 1)], [t(3, 2)], [t(4, 3), t(5, 3)]]})), vec![Some(1), None, Some(2), Some(3), None]);
        // Сезоны подкаста идут с последнего: номер берётся из `trackPosition.volume`.
        assert_eq!(disks(json!({"volumes": [[t(1, 3)], [t(2, 2), t(3, 2)], [t(4, 1)]]})), vec![Some(3), Some(2), None, Some(1)]);
        // Без `trackPosition` — номер тома по порядку; пустой том заголовка не получает.
        let bare = |id: u32| json!({"id": id, "title": "t"});
        assert_eq!(disks(json!({"volumes": [[bare(1)], [], [bare(2)]]})), vec![Some(1), Some(3)]);
    }

    #[test]
    fn track_kind() {
        let t = |kind: &str| parse_track(&json!({"id": 1, "title": "A", "type": kind})).unwrap();
        assert!(t("podcast-episode").is_episode());
        assert!(t("audiobook").is_chapter() && !t("audiobook").is_episode());
        // Сказка у оригинала — «О треке», не «О главе».
        assert!(!t("fairy-tale").is_chapter() && !t("fairy-tale").is_episode());
        assert!(!t("music").is_episode() && !t("music").is_chapter());
        let plain = parse_track(&json!({"id": 1, "title": "A"})).unwrap();
        assert!(!plain.is_episode() && !plain.is_chapter());
    }

    #[test]
    fn podcast_about_and_dates() {
        let a = parse_album(&json!({"id": 1, "title": "P", "type": "podcast", "description": "Раз&laquo;два&raquo;<br>три",
            "contentWarning": "explicit", "labels": [{"id": 7, "name": "L"}, "Без id"]})).unwrap();
        let about = a.about.unwrap();
        assert_eq!(about.description, "Раз«два»\nтри");
        assert!(about.explicit);
        assert_eq!(about.labels, vec![(NonZeroU64::new(7), "L".to_string()), (None, "Без id".to_string())]);
        assert!(parse_album(&json!({"id": 1, "title": "A", "type": "album"})).unwrap().about.is_none());
        let day = |d: &str| parse_track(&json!({"id": 1, "title": "A", "pubDate": d})).unwrap().pub_date;
        assert_eq!(day("2026-11-24"), chrono::NaiveDate::from_ymd_opt(2026, 11, 24));
        // С поясом — день по местному времени, как `new Date(pubDate)` у оригинала.
        let local = chrono::DateTime::parse_from_rfc3339("2026-11-24T12:00:00+00:00").unwrap().with_timezone(&chrono::Local).date_naive();
        assert_eq!(day("2026-11-24T12:00:00+00:00"), Some(local));
        assert_eq!(day("вчера"), None);
    }

    #[test]
    fn cutout_like_vibe_page() {
        let artist = json!({"id": 2, "name": "B", "cutoutCover": {"uri": "avatars.yandex.net/artist/%%"}});
        // Сначала фото релиза, иначе фото главного исполнителя; размер orig.
        let release = parse_track(&json!({"id": 1, "title": "A", "artists": [artist], "cutoutCover": {"uri": "avatars.yandex.net/release/%%"}})).unwrap();
        assert_eq!(release.cutout_url().as_deref(), Some("https://avatars.yandex.net/release/orig"));
        let own = parse_track(&json!({"id": 1, "title": "A", "artists": [artist]})).unwrap();
        assert_eq!(own.cutout_url().as_deref(), Some("https://avatars.yandex.net/artist/orig"));
        // Без главного исполнителя фото нет.
        let none = parse_track(&json!({"id": 1, "title": "A", "cutoutCover": {"uri": "avatars.yandex.net/release/%%"}})).unwrap();
        assert_eq!(none.cutout_url(), None);
    }

    fn variants() -> Vec<Value> {
        vec![
            json!({"codec": "mp3", "bitrateInKbps": 320, "preview": true, "downloadInfoUrl": "https://storage.mds.yandex.net/preview"}),
            json!({"codec": "mp3", "bitrateInKbps": 64, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/low"}),
            json!({"codec": "mp3", "bitrateInKbps": 192, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/mid"}),
            json!({"codec": "mp3", "bitrateInKbps": 320, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/high"}),
        ]
    }

    #[test]
    fn quality_picks_bitrate_and_resume_keeps_that_variant() {
        let arr = variants();
        assert_eq!(pick_variant(&arr, 0).unwrap()["downloadInfoUrl"], "https://storage.mds.yandex.net/high");
        assert_eq!(pick_variant(&arr, 1).unwrap()["downloadInfoUrl"], "https://storage.mds.yandex.net/mid");
        assert_eq!(pick_variant(&arr, 2).unwrap()["downloadInfoUrl"], "https://storage.mds.yandex.net/low");
        let key = variant_key(pick_variant(&arr, 0).unwrap());
        // Список пришёл в другом порядке, в настройках уже другое качество.
        let later = [
            json!({"codec": "mp3", "bitrateInKbps": 64, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/low-2"}),
            json!({"codec": "mp3", "bitrateInKbps": 320, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/high-2"}),
            json!({"codec": "aac", "bitrateInKbps": 320, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/aac"}),
        ];
        let again = find_variant(&later, &key).unwrap();
        assert_eq!(again["bitrateInKbps"], 320);
        assert_eq!(again["codec"], "mp3");
        assert_eq!(pick_variant(&later, 2).unwrap()["downloadInfoUrl"], "https://storage.mds.yandex.net/low-2");
        assert!(find_variant(&later[..1], &key).is_none());
    }

    #[test]
    fn direct_mp3_keeps_host_path_and_ts() {
        let xml = "<download-info><host>storage.mds.yandex.net</host><path>/x/y</path><ts>1700000000</ts><s>abc</s></download-info>";
        let url = direct_mp3(xml).unwrap();
        assert!(url.starts_with("https://storage.mds.yandex.net/get-mp3/"), "{url}");
        assert!(url.ends_with("/1700000000/x/y"), "{url}");
        assert_eq!(url, direct_mp3(xml).unwrap());
    }
}

#[cfg(test)]
#[test]
fn shorter_chunked_audio_is_a_different_track() {
    use std::io::Write;
    let payload = vec![42; 32_768];
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&payload).unwrap();
    assert!(!same_saved_audio(&mut file, &payload[..21_000], None, None, &std::sync::atomic::AtomicBool::new(false)).unwrap());
}

#[cfg(test)]
mod stream_variant_tests {
    use super::*;
    use serde_json::json;
    fn variants() -> Vec<Value> {
        vec![
            json!({"codec": "mp3", "bitrateInKbps": 320, "preview": true, "downloadInfoUrl": "https://storage.mds.yandex.net/preview"}),
            json!({"codec": "mp3", "bitrateInKbps": 64, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/low"}),
            json!({"codec": "mp3", "bitrateInKbps": 192, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/mid"}),
            json!({"codec": "mp3", "bitrateInKbps": 320, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/high"}),
        ]
    }

    #[test]
    fn quality_picks_bitrate_and_resume_keeps_that_variant() {
        let arr = variants();
        assert_eq!(pick_variant(&arr, 0).unwrap()["downloadInfoUrl"], "https://storage.mds.yandex.net/high");
        assert_eq!(pick_variant(&arr, 1).unwrap()["downloadInfoUrl"], "https://storage.mds.yandex.net/mid");
        assert_eq!(pick_variant(&arr, 2).unwrap()["downloadInfoUrl"], "https://storage.mds.yandex.net/low");
        let key = variant_key(pick_variant(&arr, 0).unwrap());
        let ambiguous = [arr[3].clone(), json!({"codec": "mp3", "bitrateInKbps": 320, "downloadInfoUrl": "another"})];
        assert!(find_variant(&ambiguous, &key).is_none());
        // Список пришёл в другом порядке, в настройках уже другое качество.
        let later = [
            json!({"codec": "mp3", "bitrateInKbps": 64, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/low-2"}),
            json!({"codec": "mp3", "bitrateInKbps": 320, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/high-2"}),
            json!({"codec": "aac", "bitrateInKbps": 320, "preview": false, "downloadInfoUrl": "https://storage.mds.yandex.net/aac"}),
        ];
        let again = find_variant(&later, &key).unwrap();
        assert_eq!(again["bitrateInKbps"], 320);
        assert_eq!(again["codec"], "mp3");
        assert_eq!(pick_variant(&later, 2).unwrap()["downloadInfoUrl"], "https://storage.mds.yandex.net/low-2");
        assert!(find_variant(&later[..1], &key).is_none());
    }

    #[test]
    fn direct_mp3_keeps_host_path_and_ts() {
        let xml = "<download-info><host>storage.mds.yandex.net</host><path>/x/y</path><ts>1700000000</ts><s>abc</s></download-info>";
        let url = direct_mp3(xml).unwrap();
        assert!(url.starts_with("https://storage.mds.yandex.net/get-mp3/"), "{url}");
        assert!(url.ends_with("/1700000000/x/y"), "{url}");
        assert_eq!(url, direct_mp3(xml).unwrap());
    }
}
