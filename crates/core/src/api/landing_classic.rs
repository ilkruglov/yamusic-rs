//! «Главное» и «Подкасты и книги» классического интерфейса: блоки `landing3` и каталога подкастов.

use super::landing::{trend, web_target, BlockDef, LBlock, LCard, Skeleton};
use super::target;
use super::types::{album_kind_word, parse_album, parse_artist, parse_playlist, parse_track, str_of, Album};
use crate::fmt::{plural, tracks_word};
use serde_json::Value;

pub const MAIN: &str = "/landing3?blocks=personalplaylists,play-contexts,promotions,podcasts,new-releases,new-playlists,chart,mixes";
pub const BOOKS: &str = "/non-music/catalogue";
/// Деревья «Жанры», «Настроения», «Занятия» и «Эпохи».
pub const METATAGS: &str = "/landing3/metatags";

/// Сколько строк описания у карточки: у личных плейлистов три, у остальных две.
const PERSONAL_LINES: &str = "3";
const LINES: &str = "2";

fn episodes(n: u64) -> String {
    plural(n, "выпуск", "выпуска", "выпусков")
}

/// «2026 · сингл», у обычных альбомов — год.
pub fn album_line(a: &Album, v: &Value) -> String {
    let year = v.get("year").and_then(Value::as_u64).map(|y| y.to_string()).unwrap_or_default();
    let kind = if a.kind != "single" && a.kind != "compilation" { String::new() } else { album_kind_word(&a.kind).to_lowercase() };
    let version = str_of(v, "version").to_lowercase();
    [year, if kind.is_empty() { version } else { kind }].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
}

fn album(v: &Value) -> Option<LCard> {
    let a = parse_album(v)?;
    let podcast = a.kind == "podcast" || (a.kind == "audiobook" && a.artists.is_empty());
    let count = v.get("trackCount").and_then(Value::as_u64).unwrap_or(0);
    let about = [str_of(v, "shortDescription"), str_of(v, "description")].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    Some(LCard {
        title: a.title.clone(),
        subtitle: if podcast { about } else { a.artists.clone() },
        sub2: if podcast { episodes(count) } else { album_line(&a, v) },
        extra: if podcast { LINES.into() } else { String::new() },
        covers: a.cover.iter().cloned().collect(),
        target: target::album(&a.id),
        kind: a.kind,
        ..Default::default()
    })
}

fn playlist(v: &Value, lines: &str) -> Option<LCard> {
    let p = parse_playlist(v)?;
    let likes = p.kind == "3";
    Some(LCard {
        title: p.title,
        subtitle: if likes { tracks_word(p.track_count) } else { str_of(v, "description") },
        sub2: if likes { String::new() } else { tracks_word(p.track_count) },
        extra: lines.into(),
        covers: p.covers,
        target: if likes { "likes".into() } else { target::playlist(&p.uid, &p.kind) },
        ..Default::default()
    })
}

fn artist(v: &Value) -> Option<LCard> {
    let a = parse_artist(v)?;
    Some(LCard {
        title: a.name,
        subtitle: if a.tracks > 0 { tracks_word(a.tracks) } else { String::new() },
        sub2: super::catalog::genre_names(&a.genres),
        covers: a.cover.into_iter().collect(),
        round: true,
        target: target::artist(&a.id),
        ..Default::default()
    })
}

fn card(entity: &Value) -> Option<LCard> {
    let d = entity.get("data")?;
    match entity.get("type")?.as_str()? {
        "personal-playlist" => {
            let p = d.get("data")?;
            let mut c = playlist(p, PERSONAL_LINES)?;
            // Новый плейлист отмечен точкой.
            c.pos = (p.get("everPlayed").and_then(Value::as_bool) == Some(false)) as u32;
            Some(c)
        }
        "play-context" => {
            let p = d.get("payload")?;
            match d.get("context")?.as_str()? {
                "album" => album(p),
                "artist" => artist(p),
                "playlist" => playlist(p, LINES),
                _ => None,
            }
        }
        "promotion" => Some(LCard {
            title: str_of(d, "title"),
            subtitle: str_of(d, "subtitle"),
            extra: str_of(d, "heading").to_uppercase(),
            covers: vec![str_of(d, "image")],
            target: web_target(&str_of(d, "url")),
            ..Default::default()
        }),
        "podcast" => {
            let mut c = album(d.get("podcast")?)?;
            let about = str_of(d, "description");
            if !about.is_empty() {
                c.subtitle = about;
            }
            Some(c)
        }
        "album" => album(d),
        "playlist" => playlist(d, LINES),
        "album-chart-item" => {
            let mut c = album(d.get("album")?)?;
            let pos = d.pointer("/chartPosition/position").and_then(Value::as_u64).unwrap_or(0);
            c.title = format!("{pos} {}", c.title);
            Some(c)
        }
        "mix-link" | "mix" => Some(LCard {
            title: str_of(d, "title"),
            covers: vec![[str_of(d, "backgroundImageUri"), str_of(d, "coverWhite"), str_of(d, "coverUri")].into_iter().find(|s| !s.is_empty())?],
            target: mix_target(d),
            ..Default::default()
        }),
        _ => None,
    }
}

/// «По жанру», «В настроение» и «Послушать фоном» ведут на дерево метатегов (`urlScheme`), остальные — по `url`.
fn mix_target(d: &Value) -> String {
    match str_of(d, "urlScheme").strip_prefix("yandexmusic://metatags/") {
        Some(tree) if !tree.is_empty() => format!("landing:classic-tags:{tree}"),
        _ => web_target(&str_of(d, "url")),
    }
}

fn def(id: String, kind: &str, title: String, more: bool) -> BlockDef {
    BlockDef { id, kind: kind.into(), title, desc: String::new(), uri: None, more, more_target: None, text: String::new(), lines: 0 }
}

fn tag_card(leaf: &Value) -> LCard {
    LCard { title: str_of(leaf, "title"), target: format!("landing:classic-tag:{}", str_of(leaf, "tag")), ..Default::default() }
}

fn leaves(v: &Value) -> &[Value] {
    v.get("leaves").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

/// Дерево `navigationId` из `landing3/metatags`: группа на каждый пункт с вложенными, иначе один список без заголовков.
pub fn parse_tree(v: &Value, id: &str) -> Skeleton {
    let mut sk = Skeleton::default();
    let Some(tree) = v.get("trees").and_then(Value::as_array).into_iter().flatten().find(|t| str_of(t, "navigationId") == id) else { return sk };
    sk.title = str_of(tree, "title");
    let groups: Vec<(String, Vec<LCard>)> = if leaves(tree).iter().any(|l| !leaves(l).is_empty()) {
        leaves(tree).iter().map(|l| (str_of(l, "title"), std::iter::once(l).chain(leaves(l)).map(tag_card).collect())).collect()
    } else {
        vec![(String::new(), leaves(tree).iter().map(tag_card).collect())]
    };
    for (i, (title, cards)) in groups.into_iter().enumerate() {
        let d = def(format!("classic-tags-{id}-{i}"), "CLASSIC_TAGS", title, false);
        sk.inline.insert(d.id.clone(), LBlock { cards, ..Default::default() });
        sk.head.push(d);
    }
    sk
}

/// Страница метатега (`/metatags/<тег>`): плейлисты, альбомы и исполнители лентами.
pub fn parse_metatag(v: &Value) -> Skeleton {
    let mut sk = Skeleton { title: v.pointer("/title/fullTitle").and_then(Value::as_str).unwrap_or_default().into(), ..Default::default() };
    let items = |key: &str| v.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let sections: [(&str, Vec<LCard>); 3] = [
        ("Плейлисты", items("playlists").iter().filter_map(|p| playlist(p, LINES)).collect()),
        ("Альбомы", items("albums").iter().filter_map(album).collect()),
        ("Исполнители", items("artists").iter().filter_map(artist).collect()),
    ];
    for (i, (title, cards)) in sections.into_iter().enumerate() {
        if cards.is_empty() {
            continue;
        }
        let d = def(format!("classic-tag-{i}"), "CARDS", title.into(), true);
        sk.inline.insert(d.id.clone(), LBlock { cards, ..Default::default() });
        sk.head.push(d);
    }
    sk
}

fn block(v: &Value) -> Option<(BlockDef, LBlock)> {
    let empty = Vec::new();
    let entities = v.get("entities").and_then(Value::as_array).unwrap_or(&empty);
    let kind = match v.get("type")?.as_str()? {
        "personal-playlists" => "PERSONAL_PLAYLISTS",
        "play-contexts" | "podcasts" | "new-releases" | "new-playlists" | "editorial-playlists" | "album-chart" | "recently-played" => "CARDS",
        "promotions" => "EDITORIAL_PROMOTIONS",
        "chart" => "CHART_TRACKS",
        "mixes" => "CLASSIC_MIXES",
        _ => return None,
    };
    let mut b = LBlock::default();
    if kind == "CHART_TRACKS" {
        for e in entities {
            let Some(t) = e.pointer("/data/track").and_then(parse_track) else { continue };
            let pos = e.pointer("/data/chart/position").and_then(Value::as_u64).unwrap_or(0) as u32;
            let progress = e.pointer("/data/chart/progress").and_then(Value::as_str).unwrap_or("same");
            b.tracks.push(t);
            b.chart.push((pos, trend(progress)));
        }
    } else {
        b.cards = entities.iter().filter_map(card).collect();
    }
    let def = BlockDef {
        desc: str_of(v, "description"),
        ..def(format!("classic-{}", str_of(v, "id")), kind, str_of(v, "title").trim().into(), !matches!(kind, "PERSONAL_PLAYLISTS" | "EDITORIAL_PROMOTIONS"))
    };
    Some((def, b))
}

pub fn parse(v: &Value) -> Skeleton {
    let mut sk = Skeleton::default();
    for (def, b) in v.get("blocks").and_then(Value::as_array).into_iter().flatten().filter_map(block) {
        sk.inline.insert(def.id.clone(), b);
        sk.head.push(def);
    }
    sk
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mixes_open_metatag_trees() {
        let genres = json!({"title": "По жанру", "url": "/tag/newbies", "urlScheme": "yandexmusic://metatags/genres"});
        let post = json!({"title": "Выбор редакции", "url": "/post/5d776caa24c49852264d102d", "urlScheme": "yandexmusic://post/5d776caa24c49852264d102d"});
        assert_eq!(mix_target(&genres), "landing:classic-tags:genres");
        assert_eq!(mix_target(&post), "post:5d776caa24c49852264d102d");
    }

    #[test]
    fn tree_groups_only_when_nested() {
        let v = json!({"trees": [
            {"navigationId": "moods", "title": "Настроения", "leaves": [
                {"tag": "Осенняя музыка", "title": "Осеннее"},
                {"tag": "Грустная музыка", "title": "Грустное", "leaves": [{"tag": "Спокойная музыка", "title": "Спокойное"}]},
            ]},
            {"navigationId": "activities", "title": "Занятия", "leaves": [{"tag": "Бег", "title": "Бег"}, {"tag": "За рулём", "title": "За рулём"}]},
        ]});
        let moods = parse_tree(&v, "moods");
        assert_eq!(moods.title, "Настроения");
        assert_eq!(moods.head.iter().map(|d| d.title.as_str()).collect::<Vec<_>>(), ["Осеннее", "Грустное"]);
        let sad = &moods.inline[&moods.head[1].id].cards;
        assert_eq!(sad.iter().map(|c| c.target.as_str()).collect::<Vec<_>>(), ["landing:classic-tag:Грустная музыка", "landing:classic-tag:Спокойная музыка"]);
        let acts = parse_tree(&v, "activities");
        assert_eq!((acts.head.len(), acts.head[0].title.as_str()), (1, ""));
        assert_eq!(acts.inline[&acts.head[0].id].cards.len(), 2);
    }
}
