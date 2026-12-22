//! Публикация готового файла и проверка загрузок предыдущих версий.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use yamusic_core::api::{Api, Track};
use yamusic_core::config::log;
use yamusic_core::data::save::{audio_ext, file_name_max, Naming};

pub(crate) fn download_url(api: &Api, t: &Track, flac: bool) -> Result<String, String> {
    if flac {
        match api.flac_url(&t.id) {
            Ok(Some(u)) => return Ok(u),
            Ok(None) => {}
            Err(e) => log(format!("flac {}: {e}", t.id)),
        }
    }
    api.mp3_url(&t.id, yamusic_core::api::QUALITY.load(std::sync::atomic::Ordering::Relaxed)).map(|link| link.url)
}

fn legacy_stem(t: &Track) -> String {
    file_name_max(&format!("{} — {}", t.artists, t.title), 120)
}

pub(super) struct DownloadNames<'a> {
    naming: Naming,
    legacy: HashMap<String, Option<&'a str>>,
    numbered: std::cell::OnceCell<std::io::Result<HashMap<String, std::collections::BTreeSet<u64>>>>,
}

fn numbered_downloads(dir: &std::path::Path) -> std::io::Result<HashMap<String, std::collections::BTreeSet<u64>>> {
    let mut found = HashMap::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        let Some((id, n)) = stem.strip_prefix("yamusic-").and_then(|s| s.rsplit_once('-')) else { continue };
        if let Ok(n) = n.parse::<u64>() {
            found.entry(id.to_owned()).or_insert_with(std::collections::BTreeSet::new).insert(n);
        }
    }
    Ok(found)
}

pub(super) fn legacy_names(tracks: &[Track], naming: Naming) -> DownloadNames<'_> {
    let mut names = HashMap::new();
    for track in tracks {
        let id = Some(track.id.as_str());
        names
            .entry(legacy_stem(track).to_lowercase())
            .and_modify(|known| {
                if *known != id {
                    *known = None;
                }
            })
            .or_insert(id);
    }
    DownloadNames { naming, legacy: names, numbered: Default::default() }
}

pub(super) fn track_file_stem(t: &Track, naming: Naming) -> String {
    use sha2::{Digest, Sha256};
    let id = if !t.id.is_empty() && t.id.len() <= 24 && t.id.bytes().all(|b| b.is_ascii_digit()) {
        t.id.clone()
    } else {
        format!("{:x}", Sha256::digest(t.id.as_bytes()))[..24].to_owned()
    };
    let name = match naming {
        Naming::Plain => legacy_stem(t),
        Naming::Numbered => yamusic_core::data::save::track_file_stem(t, naming),
    };
    // Оставляем место для ID и расширения в пределах 255 байт файловой системы.
    let mut end = name.len().min(255 - ".tagged.part".len() - " []".len() - id.len());
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [{id}]", &name[..end])
}

/// Трек уже скачан: готовый файл (не `.part`) с ненулевым размером.
const AUDIO_FORMATS: &[&str] = &["flac", "mp3", "m4a", "aac"];

fn download_location(
    dir: &std::path::Path,
    t: &Track,
    names: &DownloadNames<'_>,
    formats: &[&str],
    mut verify: impl FnMut(&mut std::fs::File) -> std::io::Result<bool>,
) -> std::io::Result<(String, Option<std::path::PathBuf>)> {
    use std::io::ErrorKind;
    let aliases = [legacy_stem(t), yamusic_core::data::save::track_file_stem(t, names.naming), track_file_stem(t, Naming::Plain)];
    let base = track_file_stem(t, names.naming);
    for (i, legacy) in aliases.iter().enumerate() {
        if legacy == &base || aliases[..i].contains(legacy) {
            continue;
        }
        let legacy_key = legacy.to_lowercase();
        if names.legacy.get(&legacy_key).is_none_or(|v| *v == Some(t.id.as_str())) {
            for ext in formats {
                let path = dir.join(format!("{legacy}.{ext}"));
                if let Ok(mut file) = open_download(&path) {
                    if file.metadata()?.len() > 0 && verify(&mut file)? {
                        return Ok((legacy.clone(), Some(path)));
                    }
                }
            }
        }
    }
    let id = base.rsplit_once(" [").expect("имя содержит ID").1.trim_end_matches(']');
    let mut free = None;
    let index =
        names.numbered.get_or_init(|| numbered_downloads(dir)).as_ref().map_err(|e| std::io::Error::new(e.kind(), e.to_string()))?;
    let existing = index.get(id);
    let next = (1u64..).find(|n| existing.is_none_or(|set| !set.contains(n))).unwrap();
    let candidates = std::iter::once(0).chain(existing.into_iter().flatten().copied());
    for n in candidates.chain(std::iter::once(next)) {
        let stem = if n == 0 { base.clone() } else { format!("yamusic-{id}-{n}") };
        let reserved = names.legacy.contains_key(&stem.to_lowercase());
        let mut occupied = false;
        for ext in formats {
            let path = dir.join(format!("{stem}.{ext}"));
            match open_download(&path) {
                Ok(mut file) => {
                    if file.metadata()?.len() > 0 && verify(&mut file)? {
                        return Ok((stem, Some(path)));
                    }
                    occupied = true;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) if e.kind() == ErrorKind::InvalidInput => occupied = true,
                Err(e) => return Err(e),
            }
        }
        if !occupied && !reserved {
            free.get_or_insert(stem);
        }
    }
    free.map(|stem| (stem, None)).ok_or_else(|| ErrorKind::AlreadyExists.into())
}

fn confirmed_legacy(
    file: &mut std::fs::File,
    id: &str,
    cache: &std::path::Path,
    stop: &AtomicBool,
    verify: impl FnOnce(&mut std::fs::File) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    use sha2::{Digest, Sha256};
    if yamusic_core::api::client::saved_payload(file).is_err() {
        return Ok(false);
    }
    let mut hash = Sha256::new();
    std::io::copy(&mut yamusic_core::api::client::cancellable_reader(&mut *file, stop), &mut hash)?;
    let receipt = cache.join(format!("{:x}-{:x}", Sha256::digest(id.as_bytes()), hash.finalize()));
    if std::fs::symlink_metadata(&receipt).is_ok_and(|m| m.is_file()) {
        return Ok(true);
    }
    if !verify(file)? {
        return Ok(false);
    }
    if std::fs::create_dir_all(cache).is_ok() {
        let _ = std::fs::File::create_new(receipt);
    }
    Ok(true)
}

fn open_download(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::io::{Error, ErrorKind};
    let invalid = || Error::new(ErrorKind::InvalidInput, "Ожидался обычный файл");
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(invalid());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok(file)
}

/// Каждая загрузка готовит собственный файл и публикует его после записи тегов.
pub(super) fn save_track(
    api: &Api,
    dir: &std::path::Path,
    t: &Track,
    names: &DownloadNames<'_>,
    flac: bool,
    stop: &AtomicBool,
) -> Result<std::path::PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let receipts = yamusic_core::config::dir().join("legacy-downloads");
    let locate = |formats: &[&str]| {
        download_location(dir, t, names, formats, |file| {
            confirmed_legacy(file, &t.id, &receipts, stop, |file| {
                yamusic_core::api::client::check_download(stop)?;
                let url = api
                    .mp3_url(&t.id, yamusic_core::api::QUALITY.load(std::sync::atomic::Ordering::Relaxed))
                    .map_err(std::io::Error::other)?
                    .url;
                api.matches_saved_audio(&url, file, stop)
            })
        })
        .map_err(|e| e.to_string())
    };
    let (mut stem, existing) = locate(AUDIO_FORMATS)?;
    yamusic_core::api::client::check_download(stop).map_err(|e| e.to_string())?;
    let mut upgrade_url = None;
    if let Some(path) = existing {
        if !flac || path.extension().is_some_and(|ext| ext == "flac") {
            return Ok(path);
        }
        // Готовый MP3 подходит как запасной вариант, но не заменяет запрошенный FLAC.
        let url = match api.flac_url(&t.id) {
            Ok(Some(url)) => url,
            Ok(None) => return Ok(path),
            Err(e) => {
                log(format!("flac {}: {e}", t.id));
                return Ok(path);
            }
        };
        if path.extension().is_some_and(|ext| ext == "m4a") {
            let mut file = open_download(&path).map_err(|e| e.to_string())?;
            if api.matches_saved_audio(&url, &mut file, stop).map_err(|e| e.to_string())? {
                return Ok(path);
            }
        }
        let (available, lossless) = locate(&["flac"])?;
        if let Some(path) = lossless {
            return Ok(path);
        }
        stem = available;
        upgrade_url = Some(url);
    }
    let scratch = tempfile::tempdir_in(dir).map_err(|e| e.to_string())?;
    let part = scratch.path().join("audio.part");
    let mut last = String::new();
    for attempt in 0..3 {
        if stop.load(Ordering::Relaxed) {
            return Err(yamusic_core::api::STOPPED.into());
        }
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(2 * attempt));
        }
        if stop.load(Ordering::Relaxed) {
            return Err(yamusic_core::api::STOPPED.into());
        }
        let url = upgrade_url.clone().map_or_else(|| download_url(api, t, flac), Ok);
        match url.and_then(|u| api.download_to(&u, &part, stop)) {
            Ok(n) if n > 0 => {
                last.clear();
                break;
            }
            Ok(_) => last = "пустой файл".into(),
            Err(e) => last = e,
        }
    }
    if !last.is_empty() {
        return Err(last);
    }
    let mut head = [0u8; 16];
    {
        use std::io::Read as _;
        let mut f = std::fs::File::open(&part).map_err(|e| e.to_string())?;
        let n = f.read(&mut head).map_err(|e| e.to_string())?;
        if n < head.len() {
            return Err("файл слишком короткий".into());
        }
    }
    let mut ext = audio_ext(&head);
    let remux = flac && ext == "m4a";
    let cover = if ext == "mp3" || remux { t.cover_url(400).and_then(|u| api.fetch_bytes(&u).ok()) } else { None };
    let title = if t.version.is_empty() { t.title.clone() } else { format!("{} ({})", t.title, t.version) };
    let tags = yamusic_core::data::tags::Tags {
        title: &title,
        artist: &t.artists,
        album: &t.album_title,
        year: t.year,
        track: t.position,
        cover: cover.as_deref(),
    };
    let completed = if remux {
        let tagged = scratch.path().join("remux.flac");
        match yamusic_core::audio::flac::from_mp4(
            &part,
            &tagged,
            yamusic_core::data::tags::flac_blocks(&tags, concat!("yamusic-rs ", env!("CARGO_PKG_VERSION"))),
        ) {
            Ok(()) => {
                ext = "flac";
                tagged
            }
            Err(e) => {
                log(format!("flac {}: {e}", t.id));
                part.clone()
            }
        }
    } else if ext == "mp3" {
        let tag = yamusic_core::data::tags::id3(&tags);
        let tagged = scratch.path().join("tagged.part");
        {
            use std::io::{Read as _, Seek as _, Write as _};
            let mut src = std::fs::File::open(&part).map_err(|e| e.to_string())?;
            let mut probe = vec![0u8; 10];
            let _ = src.read(&mut probe);
            let skip = yamusic_core::data::tags::existing_id3_len(&probe) as u64;
            src.seek(std::io::SeekFrom::Start(skip)).map_err(|e| e.to_string())?;
            let mut out = std::fs::File::create(&tagged).map_err(|e| e.to_string())?;
            out.write_all(&tag).map_err(|e| e.to_string())?;
            std::io::copy(&mut src, &mut out).map_err(|e| e.to_string())?;
            out.sync_all().map_err(|e| e.to_string())?;
        }
        tagged
    } else {
        part.clone()
    };
    let path = dir.join(format!("{stem}.{ext}"));
    let mut file = open_download(&completed).map_err(|e| e.to_string())?;
    let temp = tempfile::TempPath::try_from_path(completed).map_err(|e| e.to_string())?;
    if stop.load(Ordering::Relaxed) {
        return Err(yamusic_core::api::STOPPED.into());
    }
    match temp.persist_noclobber(&path) {
        Ok(()) => {}
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            let mut winner = open_download(&path).map_err(|e| e.to_string())?;
            let same = yamusic_core::api::client::same_saved_files(&mut file, &mut winner, stop).map_err(|e| e.to_string())?;
            if !same {
                return Err("Выбранное имя уже занято другим файлом".into());
            }
        }
        Err(e) => return Err(e.error.to_string()),
    }
    let _ = confirmed_legacy(&mut file, &t.id, &receipts, stop, |_| Ok(true));
    Ok(path)
}

#[cfg(test)]
#[test]
fn downloads_with_same_title_keep_both_recordings() {
    let first = yamusic_core::api::parse_track(&serde_json::json!({"id":1,"title":"Трек"})).unwrap();
    let mut second = first.clone();
    second.id = "2".into();
    assert_ne!(track_file_stem(&first, Naming::Plain), track_file_stem(&second, Naming::Plain));
    second.title = "я".repeat(140);
    assert!(format!("{}.tagged.part", track_file_stem(&second, Naming::Plain)).len() <= 255);
}

#[cfg(test)]
#[test]
fn legacy_download_rejects_names_shared_by_different_ids() {
    let mut t = yamusic_core::api::parse_track(&serde_json::json!({"id":12,"title":"Песня","artists":[{"id":1,"name":"Группа"}]})).unwrap();
    let mut tracks = vec![t.clone(), t.clone()];
    assert_eq!(legacy_names(&tracks, Naming::Plain).legacy["группа — песня"], Some("12"));
    t.id = "13".into();
    tracks.push(t);
    assert_eq!(legacy_names(&tracks, Naming::Plain).legacy["группа — песня"], None);
}

#[cfg(test)]
#[test]
fn legacy_receipt_is_scoped_to_track_and_complete_payload() {
    use std::io::{Seek, Write};
    let cache = tempfile::tempdir().unwrap();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"fLaC-long-enough-for-a-header").unwrap();
    assert!(confirmed_legacy(&mut file, "12", cache.path(), &AtomicBool::new(false), |_| Ok(true)).unwrap());
    assert!(confirmed_legacy(&mut file, "12", cache.path(), &AtomicBool::new(false), |_| panic!("unnecessary network request")).unwrap());
    assert!(!confirmed_legacy(&mut file, "13", cache.path(), &AtomicBool::new(false), |_| Ok(false)).unwrap());
    file.seek(std::io::SeekFrom::End(-1)).unwrap();
    file.write_all(b"x").unwrap();
    assert!(!confirmed_legacy(&mut file, "12", cache.path(), &AtomicBool::new(false), |_| Ok(false)).unwrap());
}

#[cfg(test)]
#[test]
fn colliding_legacy_name_does_not_occupy_another_tracks_id() {
    use std::io::{Read, Seek};
    let first = yamusic_core::api::parse_track(&serde_json::json!({"id":12,"title":"Песня","artists":[{"id":1,"name":"Группа"}]})).unwrap();
    let mut second = first.clone();
    second.id = "13".into();
    second.title += " [12]";
    let tracks = [first, second];
    let names = legacy_names(&tracks, Naming::Plain);
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("Группа — Песня [12].mp3");
    std::fs::write(&path, b"ID3 second track 13").unwrap();
    let (stem, existing) = download_location(folder.path(), &tracks[0], &names, AUDIO_FORMATS, |_| Ok(false)).unwrap();
    assert!(existing.is_none());
    assert_ne!(stem, track_file_stem(&tracks[0], Naming::Plain));
    let (_, existing) = download_location(folder.path(), &tracks[1], &names, AUDIO_FORMATS, |file| {
        file.rewind().unwrap();
        let mut data = Vec::new();
        file.read_to_end(&mut data).unwrap();
        Ok(data == b"ID3 second track 13")
    })
    .unwrap();
    assert_eq!(existing, Some(path));
}

#[cfg(test)]
#[test]
fn reuse_numbered_download_after_earlier_collision_disappears() {
    let t = yamusic_core::api::parse_track(&serde_json::json!({"id": 12, "title": "Song"})).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let names = legacy_names(std::slice::from_ref(&t), Naming::Plain);
    let expected = folder.path().join("yamusic-12-2.mp3");
    std::fs::write(&expected, b"confirmed existing audio").unwrap();
    let (_, existing) = download_location(folder.path(), &t, &names, AUDIO_FORMATS, |_| Ok(true)).unwrap();
    assert_eq!(existing, Some(expected));
}

#[cfg(test)]
#[test]
fn failed_legacy_verification_aborts_name_selection() {
    let t = yamusic_core::api::parse_track(&serde_json::json!({"id":12, "title":"Song"})).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let names = legacy_names(std::slice::from_ref(&t), Naming::Plain);
    std::fs::write(folder.path().join(format!("{}.mp3", legacy_stem(&t))), b"previous download").unwrap();
    let error = download_location(folder.path(), &t, &names, AUDIO_FORMATS, |_| Err(std::io::ErrorKind::TimedOut.into())).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

#[cfg(test)]
#[test]
fn lossless_download_keeps_the_existing_mp3_and_reuses_the_flac() {
    let t = yamusic_core::api::parse_track(&serde_json::json!({"id": 7, "title": "Song"})).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let names = legacy_names(std::slice::from_ref(&t), Naming::Plain);
    let stem = track_file_stem(&t, Naming::Plain);
    let mp3 = folder.path().join(format!("{stem}.mp3"));
    std::fs::write(&mp3, b"saved mp3").unwrap();
    let locate = |formats: &[&str]| download_location(folder.path(), &t, &names, formats, |_| Ok(true)).unwrap();
    assert_eq!(locate(AUDIO_FORMATS).1.as_ref(), Some(&mp3));
    assert_eq!(locate(&["flac"]), (stem.clone(), None));
    let flac = folder.path().join(format!("{stem}.flac"));
    std::fs::write(&flac, b"saved flac").unwrap();
    assert_eq!(locate(AUDIO_FORMATS).1, Some(flac));
    assert!(mp3.is_file());
}

#[cfg(test)]
#[test]
fn verify_each_existing_file_once() {
    let t = yamusic_core::api::parse_track(&serde_json::json!({"id":12, "title":"Song"})).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let names = legacy_names(std::slice::from_ref(&t), Naming::Plain);
    let base = track_file_stem(&t, Naming::Plain);
    std::fs::write(folder.path().join(format!("{base}.mp3")), b"different song").unwrap();
    let mut calls = 0;
    let (_, file) = download_location(folder.path(), &t, &names, AUDIO_FORMATS, |_| {
        calls += 1;
        Ok(false)
    })
    .unwrap();
    assert!(file.is_none());
    assert_eq!(calls, 1);
}
