use anyhow::{anyhow, Result};
use media_db::queries::{files, movies, music, tv};
use media_db::{Billing, BrowseItem, MediaKind};
use rusqlite::Connection;

use crate::objectid::ObjectId;

pub const CLASS_FOLDER: &str = "object.container.storageFolder";
const CLASS_MOVIE_GENRE: &str = "object.container.genre.movieGenre";
const CLASS_MUSIC_GENRE: &str = "object.container.genre.musicGenre";
const CLASS_ARTIST: &str = "object.container.person.musicArtist";
const CLASS_PERSON: &str = "object.container.person";

/// By Rating buckets: (label, lo, hi) with lo <= rating < hi. The final
/// "Unrated" bucket is index RATING_BUCKETS.len().
pub(crate) const RATING_BUCKETS: &[(&str, f64, f64)] = &[
    ("9 and above", 9.0, 10.1),
    ("8 – 9", 8.0, 9.0),
    ("7 – 8", 7.0, 8.0),
    ("6 – 7", 6.0, 7.0),
    ("Below 6", 0.0, 6.0),
];

fn rating_bucket_title(bucket: usize) -> String {
    RATING_BUCKETS
        .get(bucket)
        .map(|(label, ..)| label.to_string())
        .unwrap_or_else(|| "Unrated".to_string())
}

/// Movies in a rating bucket, titles prefixed with the score (DIDL has no
/// widely-supported rating field, so it rides in the display name).
fn rating_bucket_items(conn: &Connection, bucket: usize) -> Result<Vec<media_db::BrowseItem>> {
    let mut movies_in_bucket = match RATING_BUCKETS.get(bucket) {
        Some((_, lo, hi)) => movies::by_rating(conn, *lo, *hi)?,
        None => movies::unrated(conn)?,
    };
    for movie in &mut movies_in_bucket {
        if let Some(rating) = movie.rating {
            movie.title = format!("{rating:.1} · {}", movie.title);
        }
    }
    Ok(movies_in_bucket)
}
const CLASS_ALBUM: &str = "object.container.album.musicAlbum";

/// What is known of the thing a container stands for: a series, a season
/// or an album. Empty for the containers that only sort things.
#[derive(Default)]
pub struct About {
    pub imdb_id: Option<String>,
    pub plot: Option<String>,
    pub rating: Option<f64>,
    /// ISO, or the year alone.
    pub date: Option<String>,
    /// The series' name as it is, without the year the title carries.
    pub series: Option<String>,
    pub season: Option<i64>,
    pub artist: Option<String>,
    /// Comma-separated.
    pub genre: Option<String>,
    pub billing: Billing,
}

/// One DIDL-Lite entry, fully resolved (ids as strings, parent included).
pub enum Entry {
    Container {
        id: String,
        parent: String,
        title: String,
        class: &'static str,
        /// A file id whose /art/{id} image decorates this container.
        art_item: Option<i64>,
        /// Path of a picture made for it, which goes before that one
        /// (see folders.rs).
        picture: Option<String>,
        about: About,
    },
    Item {
        id: String,
        parent: String,
        item: BrowseItem,
    },
}

impl Entry {
    /// Path of the picture a container is shown with.
    pub fn picture(&self) -> Option<String> {
        match self {
            Entry::Container { art_item, picture, .. } => {
                picture.clone().or_else(|| art_item.map(|id| format!("/art/{id}")))
            }
            Entry::Item { .. } => None,
        }
    }
}

fn container(id: &ObjectId, parent: &ObjectId, title: impl Into<String>) -> Entry {
    container_class(id, parent, title, CLASS_FOLDER)
}

fn container_class(
    id: &ObjectId,
    parent: &ObjectId,
    title: impl Into<String>,
    class: &'static str,
) -> Entry {
    Entry::Container {
        id: id.to_id(),
        parent: parent.to_id(),
        title: title.into(),
        class,
        art_item: None,
        picture: None,
        about: About::default(),
    }
}

fn with_art(mut entry: Entry, art: Option<i64>) -> Entry {
    if let Entry::Container { art_item, .. } = &mut entry {
        *art_item = art;
    }
    entry
}

fn with_about(mut entry: Entry, known: About) -> Entry {
    if let Entry::Container { about, .. } = &mut entry {
        *about = known;
    }
    entry
}

/// A series container, with what its tvshow.nfo says of it.
fn series_container(
    conn: &Connection,
    series: &str,
    parent: &ObjectId,
    year: Option<i64>,
    art: Option<i64>,
) -> Result<Entry> {
    let title = series_title(series, year);
    let entry = with_art(container(&ObjectId::TvSeries(series.to_string()), parent, title), art);
    let meta = tv::series_info(conn, series)?.unwrap_or_default();
    Ok(with_about(entry, About {
        imdb_id: meta.imdb_id,
        plot: meta.plot,
        rating: meta.rating,
        date: meta.premiered.or(year.map(|y| y.to_string())),
        series: Some(series.to_string()),
        genre: meta.genres,
        billing: meta.billing,
        ..About::default()
    }))
}

/// A season container, with what its season.nfo says of it.
fn season_container(
    conn: &Connection,
    series: &str,
    season: i64,
    year: Option<i64>,
    art: Option<i64>,
) -> Result<Entry> {
    let id = ObjectId::TvSeason { series: series.to_string(), season };
    let parent = ObjectId::TvSeries(series.to_string());
    let entry = with_art(container(&id, &parent, season_title(season, year)), art);
    Ok(with_about(entry, About {
        plot: tv::season_info(conn, series, season)?,
        date: year.map(|y| y.to_string()),
        series: Some(series.to_string()),
        season: Some(season),
        ..About::default()
    }))
}

/// An album container, under its artist.
fn album_container(artist: String, album: String, year: Option<i64>, art: Option<i64>) -> Entry {
    let id = ObjectId::MusicAlbum { artist: artist.clone(), album: album.clone() };
    let entry = container_class(&id, &ObjectId::MusicArtist(artist.clone()), album, CLASS_ALBUM);
    with_about(with_art(entry, art), About {
        date: year.map(|y| y.to_string()),
        // The name tracks without one are filed under is not an artist's.
        artist: Some(artist).filter(|a| a != "Unknown Artist"),
        ..About::default()
    })
}

fn item(parent: &ObjectId, item: BrowseItem) -> Entry {
    Entry::Item {
        id: ObjectId::Item(item.file_id).to_id(),
        parent: parent.to_id(),
        item,
    }
}

/// Movies carry their year in the title — "The Game (1997)" — since few
/// clients surface dc:date in lists. Skipped where it would be redundant
/// (a single-year container) or misleading (the Folders view, which shows
/// files as they are on disk).
fn items(parent: &ObjectId, list: Vec<BrowseItem>) -> Vec<Entry> {
    let suffix_year = !matches!(
        parent,
        ObjectId::MoviesYear(_) | ObjectId::Dir { .. } | ObjectId::Item(_)
    );
    list.into_iter()
        .map(|mut i| {
            if suffix_year && i.kind == MediaKind::Movies {
                if let Some(year) = i.year {
                    i.title = format!("{} ({year})", i.title);
                }
            }
            item(parent, i)
        })
        .collect()
}

/// Wrap already-chosen items as DIDL entries under a given parent, with
/// no view-specific decoration (search results carry their own qualified
/// titles and have no natural container).
pub fn entries_for(parent: &ObjectId, list: Vec<BrowseItem>) -> Vec<Entry> {
    list.into_iter().map(|i| item(parent, i)).collect()
}

fn root_title(path: &str) -> String {
    // A whole drive or "/" has no last part, and goes by all of it.
    let name = std::path::Path::new(path).file_name();
    name.map_or(path.into(), |n| n.to_string_lossy()).into_owned()
}

/// "Season 2 (2001)" — the year is the season's earliest air date on
/// hand, when the sidecars carry any.
fn season_title(season: i64, year: Option<i64>) -> String {
    let base = if season == 0 { "Specials".to_string() } else { format!("Season {season}") };
    match year {
        Some(y) => format!("{base} ({y})"),
        None => base,
    }
}

/// "Curb Your Enthusiasm (2000)" — the premiere year, like a movie's.
fn series_title(series: &str, year: Option<i64>) -> String {
    match year {
        Some(y) => format!("{series} ({y})"),
        None => series.to_string(),
    }
}

/// A recently-added movie keeps its title (the All Movies name is clear on
/// its own); TV and music entries get a fully-qualified name since a bare
/// episode or track title means little out of context.
pub fn recent_tv_title(ep: &media_db::BrowseItem) -> String {
    let series = ep.series.as_deref().unwrap_or("Unknown Series");
    match (ep.season, ep.episode) {
        (Some(s), Some(e)) => format!("{series} S{s:02}E{e:02} - {}", ep.title),
        _ => format!("{series} - {}", ep.title),
    }
}

pub fn recent_track_title(track: &media_db::BrowseItem) -> String {
    let artist = track.artist.as_deref().unwrap_or("Unknown Artist");
    match &track.album {
        Some(album) => format!("{artist} - {album} - {}", track.title),
        None => format!("{artist} - {}", track.title),
    }
}

/// Children of a container, for BrowseDirectChildren.
pub fn browse_children(
    conn: &Connection,
    oid: &ObjectId,
    recent_count: usize,
) -> Result<Vec<Entry>> {
    use ObjectId::*;
    Ok(match oid {
        Root => {
            let roots = files::list_roots(conn)?;
            let mut out = Vec::new();
            for (kind, node, title) in [
                (MediaKind::Movies, Movies, "Movies"),
                (MediaKind::Music, Music, "Music"),
                (MediaKind::Tv, Tv, "TV Shows"),
            ] {
                if roots.iter().any(|r| r.kind == kind) {
                    out.push(container(&node, &Root, title));
                }
            }
            out
        }

        Movies => vec![
            container(&MoviesAll, oid, "All Movies"),
            container(&MoviesRecent, oid, "Recently Added"),
            container(&MoviesUhd, oid, "4K"),
            container(&MoviesByYear, oid, "By Year"),
            container(&MoviesByDecade, oid, "By Decade"),
            container(&MoviesByGenre, oid, "By Genre"),
            container(&MoviesByDirector, oid, "By Director"),
            container(&MoviesByFranchise, oid, "By Franchise"),
            container(&MoviesByRating, oid, "By Rating"),
            container(&MoviesFolders, oid, "Folders"),
        ],
        MoviesAll => items(oid, movies::all_movies(conn)?),
        MoviesRecent => items(oid, movies::recent(conn, recent_count)?),
        MoviesUhd => items(oid, movies::uhd(conn)?),
        MoviesByYear => movies::years(conn)?
            .into_iter()
            .map(|y| container(&MoviesYear(y), oid, y.to_string()))
            .collect(),
        MoviesYear(y) => items(oid, movies::by_year(conn, *y)?),
        MoviesByDecade => movies::decades(conn)?
            .into_iter()
            .map(|d| container(&MoviesDecade(d), oid, format!("{d}s")))
            .collect(),
        MoviesDecade(d) => items(oid, movies::by_decade(conn, *d)?),
        MoviesByGenre => movies::genres(conn)?
            .into_iter()
            .map(|(id, name)| container_class(&MoviesGenre(id), oid, name, CLASS_MOVIE_GENRE))
            .collect(),
        MoviesGenre(g) => items(oid, movies::by_genre(conn, *g)?),
        MoviesByDirector => movies::directors(conn)?
            .into_iter()
            .map(|(id, name)| container_class(&MoviesDirector(id), oid, name, CLASS_PERSON))
            .collect(),
        MoviesDirector(d) => items(oid, movies::by_director(conn, *d)?),
        MoviesByFranchise => movies::franchises(conn)?
            .into_iter()
            .map(|(name, art)| {
                with_art(container(&MoviesFranchise(name.clone()), oid, name), art)
            })
            .collect(),
        MoviesFranchise(name) => items(oid, movies::by_franchise(conn, name)?),
        MoviesByRating => (0..=RATING_BUCKETS.len())
            .map(|bucket| container(&MoviesRating(bucket), oid, rating_bucket_title(bucket)))
            .collect(),
        MoviesRating(bucket) => items(oid, rating_bucket_items(conn, *bucket)?),
        MoviesFolders => folder_roots(conn, MediaKind::Movies, oid)?,

        Music => vec![
            container(&MusicRecent, oid, "Recently Added"),
            container(&MusicArtists, oid, "Artists"),
            container(&MusicAlbums, oid, "Albums"),
            container(&MusicByGenre, oid, "Genres"),
            container(&MusicFolders, oid, "Folders"),
        ],
        MusicRecent => {
            let tracks = music::recent(conn, recent_count)?
                .into_iter()
                .map(|mut t| {
                    t.title = recent_track_title(&t);
                    t
                })
                .collect();
            items(oid, tracks)
        }
        MusicArtists => music::artists(conn)?
            .into_iter()
            .map(|a| container_class(&MusicArtist(a.clone()), oid, a, CLASS_ARTIST))
            .collect(),
        MusicArtist(artist) => music::albums_for_artist(conn, artist)?
            .into_iter()
            .map(|(artist, album, art, year)| album_container(artist, album, year, art))
            .collect(),
        MusicAlbums => music::albums(conn)?
            .into_iter()
            .map(|(artist, album, art, year)| album_container(artist, album, year, art))
            .collect(),
        MusicAlbum { artist, album } => items(oid, music::tracks_for_album(conn, artist, album)?),
        MusicByGenre => music::genres(conn)?
            .into_iter()
            .map(|(id, name)| container_class(&MusicGenre(id), oid, name, CLASS_MUSIC_GENRE))
            .collect(),
        MusicGenre(g) => items(oid, music::by_genre(conn, *g)?),
        MusicFolders => folder_roots(conn, MediaKind::Music, oid)?,

        Tv => {
            let mut out = vec![
                container(&TvRecent, oid, "Recently Added"),
                container(&TvUhd, oid, "4K"),
                container(&TvFolders, oid, "Folders"),
            ];
            for (series, art, year) in tv::series_list(conn)? {
                out.push(series_container(conn, &series, oid, year, art)?);
            }
            out
        }
        TvUhd => {
            let eps = tv::uhd(conn)?
                .into_iter()
                .map(|mut ep| {
                    ep.title = recent_tv_title(&ep);
                    ep
                })
                .collect();
            items(oid, eps)
        }
        TvRecent => {
            let eps = tv::recent(conn, recent_count)?
                .into_iter()
                .map(|mut ep| {
                    ep.title = recent_tv_title(&ep);
                    ep
                })
                .collect();
            items(oid, eps)
        }
        TvSeries(series) => tv::seasons(conn, series)?
            .into_iter()
            .map(|(season, art, year)| season_container(conn, series, season, year, art))
            .collect::<Result<_>>()?,
        TvSeason { series, season } => {
            let eps = tv::episodes(conn, series, *season)?
                .into_iter()
                .map(|mut ep| {
                    if let Some(n) = ep.episode {
                        ep.title = format!("{n:02} - {}", ep.title);
                    }
                    ep
                })
                .collect();
            items(oid, eps)
        }
        TvFolders => folder_roots(conn, MediaKind::Tv, oid)?,

        Dir { root_id, rel_dir } => {
            let (subdirs, files_in_dir) = files::dir_children(conn, *root_id, rel_dir)?;
            let mut out = Vec::new();
            for name in subdirs {
                let child_rel = if rel_dir.is_empty() {
                    name.clone()
                } else {
                    format!("{rel_dir}/{name}")
                };
                out.push(container(
                    &Dir { root_id: *root_id, rel_dir: child_rel },
                    oid,
                    name,
                ));
            }
            out.extend(items(oid, files_in_dir));
            out
        }

        Item(_) => Vec::new(),
    })
}

fn folder_roots(conn: &Connection, kind: MediaKind, parent: &ObjectId) -> Result<Vec<Entry>> {
    let roots = files::roots_of_kind(conn, kind)?;
    // Multiple roots of one kind often share a basename ("Movies" on two
    // volumes); include one more path component to tell them apart.
    let mut basenames = std::collections::HashMap::new();
    for r in &roots {
        *basenames.entry(root_title(&r.path)).or_insert(0usize) += 1;
    }
    Ok(roots
        .into_iter()
        .map(|r| {
            let base = root_title(&r.path);
            let title = if basenames[&base] > 1 {
                let parent_dir = std::path::Path::new(&r.path)
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                format!("{base} ({parent_dir})")
            } else {
                base
            };
            container(
                &ObjectId::Dir { root_id: r.id, rel_dir: String::new() },
                parent,
                title,
            )
        })
        .collect())
}

/// The object itself, for BrowseMetadata.
pub fn browse_metadata(conn: &Connection, oid: &ObjectId) -> Result<Entry> {
    use ObjectId::*;
    let entry = match oid {
        Root => container(&Root, &Root, "Media"),
        Movies => container(oid, &Root, "Movies"),
        MoviesAll => container(oid, &Movies, "All Movies"),
        MoviesRecent => container(oid, &Movies, "Recently Added"),
        MoviesUhd => container(oid, &Movies, "4K"),
        TvUhd => container(oid, &Tv, "4K"),
        MusicRecent => container(oid, &Music, "Recently Added"),
        TvRecent => container(oid, &Tv, "Recently Added"),
        MoviesByYear => container(oid, &Movies, "By Year"),
        MoviesYear(y) => container(oid, &MoviesByYear, y.to_string()),
        MoviesByDecade => container(oid, &Movies, "By Decade"),
        MoviesDecade(d) => container(oid, &MoviesByDecade, format!("{d}s")),
        MoviesByGenre => container(oid, &Movies, "By Genre"),
        MoviesGenre(g) => {
            container_class(oid, &MoviesByGenre, genre_name(conn, *g)?, CLASS_MOVIE_GENRE)
        }
        MoviesByDirector => container(oid, &Movies, "By Director"),
        MoviesDirector(d) => {
            let name: String =
                conn.query_row("SELECT name FROM directors WHERE id = ?1", [d], |r| r.get(0))?;
            container_class(oid, &MoviesByDirector, name, CLASS_PERSON)
        }
        MoviesByFranchise => container(oid, &Movies, "By Franchise"),
        MoviesFranchise(name) => container(oid, &MoviesByFranchise, name.clone()),
        MoviesByRating => container(oid, &Movies, "By Rating"),
        MoviesRating(bucket) => {
            container(oid, &MoviesByRating, rating_bucket_title(*bucket))
        }
        MoviesFolders => container(oid, &Movies, "Folders"),
        Music => container(oid, &Root, "Music"),
        MusicArtists => container(oid, &Music, "Artists"),
        // An artist's and an album's own pages carry a track's picture, as
        // the album list under an artist already does for each album.
        MusicArtist(a) => with_art(
            container_class(oid, &MusicArtists, a.clone(), CLASS_ARTIST),
            music::artist_art(conn, a)?,
        ),
        MusicAlbums => container(oid, &Music, "Albums"),
        MusicAlbum { artist, album } => album_container(
            artist.clone(),
            album.clone(),
            music::album_year(conn, artist, album)?,
            music::album_art(conn, artist, album)?,
        ),
        MusicByGenre => container(oid, &Music, "Genres"),
        MusicGenre(g) => {
            container_class(oid, &MusicByGenre, genre_name(conn, *g)?, CLASS_MUSIC_GENRE)
        }
        MusicFolders => container(oid, &Music, "Folders"),
        Tv => container(oid, &Root, "TV Shows"),
        TvSeries(s) => {
            series_container(conn, s, &Tv, tv::series_year(conn, s)?, tv::series_art(conn, s)?)?
        }
        TvSeason { series, season } => season_container(
            conn,
            series,
            *season,
            tv::season_year(conn, series, *season)?,
            tv::season_art(conn, series, *season)?,
        )?,
        TvFolders => container(oid, &Tv, "Folders"),
        Dir { root_id, rel_dir } => {
            let root = files::get_root(conn, *root_id)?
                .ok_or_else(|| anyhow!("unknown root {root_id}"))?;
            let folders_node = match root.kind {
                MediaKind::Movies => MoviesFolders,
                MediaKind::Music => MusicFolders,
                MediaKind::Tv => TvFolders,
            };
            if rel_dir.is_empty() {
                container(oid, &folders_node, root_title(&root.path))
            } else {
                let (parent_rel, name) = match rel_dir.rsplit_once('/') {
                    Some((p, n)) => (p.to_string(), n.to_string()),
                    None => (String::new(), rel_dir.clone()),
                };
                container(
                    oid,
                    &Dir { root_id: *root_id, rel_dir: parent_rel },
                    name,
                )
            }
        }
        Item(file_id) => {
            let browse = files::browse_item(conn, *file_id)?
                .ok_or_else(|| anyhow!("no such item {file_id}"))?;
            let row = files::get_file(conn, *file_id)?
                .ok_or_else(|| anyhow!("no such file {file_id}"))?;
            let rel_dir = row
                .rel_path
                .rsplit_once('/')
                .map(|(d, _)| d.to_string())
                .unwrap_or_default();
            item(&Dir { root_id: row.root_id, rel_dir }, browse)
        }
    };
    Ok(entry)
}

fn genre_name(conn: &Connection, id: i64) -> Result<String> {
    Ok(conn.query_row("SELECT name FROM genres WHERE id = ?1", [id], |r| r.get(0))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use media_db::queries::music::TrackMeta;
    use media_db::TechInfo;

    fn billing(tagline: &str, certificate: &str, studio: &str, lead: &str) -> Billing {
        let member = |name: &str, role: Option<&str>| media_db::CastMember { name: name.into(), role: role.map(Into::into) };
        Billing {
            tagline: Some(tagline.into()),
            certificate: Some(certificate.into()),
            studios: vec![studio.into(), "Other & Co".into()],
            cast: vec![member(lead, Some("The \"Lead\"")), member("Un Credited", None)],
        }
    }

    /// A film in two copies, only the lesser with a sidecar; an episode of
    /// a described series; a track on a dated album.
    fn library(dir: &std::path::Path) -> Connection {
        let _ = std::fs::remove_dir_all(dir);
        let mut conn = media_db::open_rw(&dir.join("media.db")).unwrap();
        let kinds = [("/f", MediaKind::Movies), ("/t", MediaKind::Tv), ("/m", MediaKind::Music)];
        let roots = files::sync_roots(&conn, &kinds.map(|(p, k)| (p.to_string(), k))).unwrap();
        let add = |conn: &Connection, kind: MediaKind, name: &str, size: i64| {
            let root = roots.iter().find(|r| r.kind == kind).unwrap().id;
            files::upsert_pending(conn, root, name, size, 1, kind, "video/mp4").unwrap()
        };
        let tech = TechInfo::default();
        let hd = add(&conn, MediaKind::Movies, "Heat.1080p.mp4", 1);
        let uhd = add(&conn, MediaKind::Movies, "Heat.2160p.mp4", 2);
        movies::finalize_movie(
            &mut conn, hd, &tech, "Heat", "Heat", Some(1995), Some(8.3), Some("A thief & a cop."),
            Some("tt0113277"), None, &["Crime".into()], &["Michael Mann".into()],
            &billing("A crime saga.", "R", "Warner", "Al Pacino"),
        )
        .unwrap();
        movies::finalize_movie(&mut conn, uhd, &tech, "Heat", "Heat", Some(1995), None, None, None, None, &[], &[], &Billing::default()).unwrap();
        let ep = add(&conn, MediaKind::Tv, "e.mp4", 1);
        tv::finalize_episode(
            &mut conn, ep, &tech, "Show", 2, 3, "Pilot", Some("It begins."), Some(7.9), Some("tt0000002"), Some("2001-03-04"),
        )
        .unwrap();
        let meta = tv::SeriesMeta {
            plot: Some("All of it.".into()),
            rating: Some(9.0),
            imdb_id: Some("tt0000001".into()),
            premiered: Some("2000-10-15".into()),
            genres: Some("Drama, Comedy".into()),
            billing: billing("See it.", "TV-MA", "HBO", "Ann Actor"),
        };
        // Named as its folder is, which need not be as the episodes have it.
        tv::upsert_series(&conn, "SHOW", &meta).unwrap();
        tv::upsert_season(&conn, "Show", 2, Some("The second year.")).unwrap();
        let track = add(&conn, MediaKind::Music, "s.flac", 1);
        let meta = TrackMeta {
            title: "Song".into(),
            artist: Some("Singer".into()),
            album_artist: Some("Band".into()),
            album: Some("Album".into()),
            year: Some(1977),
            genres: vec!["Rock".into()],
            ..TrackMeta::default()
        };
        music::finalize_track(&mut conn, track, &tech, &meta).unwrap();
        conn
    }

    #[test]
    fn what_is_known_is_told_wherever_a_thing_is_listed() {
        let dir = std::env::temp_dir().join(format!("tree-about-test-{}", std::process::id()));
        let conn = library(&dir);
        let listed = |id: &ObjectId| crate::didl::render(&browse_children(&conn, id, 25).unwrap(), "http://h");
        let alone = |id: &ObjectId| crate::didl::render(&[browse_metadata(&conn, id).unwrap()], "http://h");
        let folder = |kind| ObjectId::Dir { root_id: files::roots_of_kind(&conn, kind).unwrap()[0].id, rel_dir: String::new() };
        let item = |id: &ObjectId| match browse_children(&conn, id, 25).unwrap().remove(0) {
            Entry::Item { item, .. } => ObjectId::Item(item.file_id),
            Entry::Container { .. } => panic!("not an item"),
        };
        let has = |xml: &str, wanted: &[&str]| {
            for w in wanted {
                assert!(xml.contains(w), "{w} in {xml}");
            }
        };

        // The better copy leads and has no sidecar; the other speaks for both.
        let film = [
            "<dc:date>1995-01-01</dc:date>",
            "<dc:description>IMDb 8.3/10 · A crime saga. · A thief &amp; a cop.</dc:description>",
            "<upnp:longDescription>A thief &amp; a cop.</upnp:longDescription>",
            "<xbmc:rating>8.3</xbmc:rating>",
            "<upnp:genre>Crime</upnp:genre>",
            "<upnp:director>Michael Mann</upnp:director><upnp:rating>R</upnp:rating>",
            "<dc:publisher>Warner</dc:publisher><dc:publisher>Other &amp; Co</dc:publisher>",
            "<upnp:actor role=\"The &quot;Lead&quot;\">Al Pacino</upnp:actor><upnp:actor>Un Credited</upnp:actor>",
        ];
        has(&listed(&ObjectId::MoviesAll), &film);
        has(&listed(&folder(MediaKind::Movies)), &film);

        let season = ObjectId::TvSeason { series: "Show".into(), season: 2 };
        let episode = [
            "<dc:date>2001-03-04</dc:date>",
            "<dc:description>IMDb 7.9/10 · It begins.</dc:description>",
            "<upnp:programTitle>Pilot</upnp:programTitle>",
            // The series' own, but for the tagline.
            "<upnp:genre>Drama, Comedy</upnp:genre><upnp:rating>TV-MA</upnp:rating><dc:publisher>HBO</dc:publisher>",
            "<upnp:actor role=\"The &quot;Lead&quot;\">Ann Actor</upnp:actor>",
            "<upnp:seriesTitle>Show</upnp:seriesTitle><upnp:episodeSeason>2</upnp:episodeSeason>",
        ];
        for xml in [listed(&season), listed(&ObjectId::TvRecent), listed(&folder(MediaKind::Tv)), alone(&item(&season))] {
            has(&xml, &episode);
        }

        let series = ObjectId::TvSeries("Show".into());
        for xml in [listed(&ObjectId::Tv), alone(&series)] {
            has(&xml, &[
                "<dc:date>2000-10-15</dc:date>",
                "<dc:description>IMDb 9.0/10 · See it. · All of it.</dc:description>",
                "<upnp:longDescription>All of it.</upnp:longDescription>",
                "<upnp:genre>Drama, Comedy</upnp:genre><upnp:rating>TV-MA</upnp:rating><dc:publisher>HBO</dc:publisher>",
                "<upnp:actor role=\"The &quot;Lead&quot;\">Ann Actor</upnp:actor>",
                "<upnp:seriesTitle>Show</upnp:seriesTitle>",
            ]);
        }
        for xml in [listed(&series), alone(&season)] {
            has(&xml, &[
                "<dc:date>2001-01-01</dc:date>",
                "<dc:description>The second year.</dc:description>",
                "<upnp:seriesTitle>Show</upnp:seriesTitle><upnp:episodeSeason>2</upnp:episodeSeason>",
            ]);
        }

        let album = ObjectId::MusicAlbum { artist: "Band".into(), album: "Album".into() };
        for xml in [listed(&ObjectId::MusicAlbums), listed(&ObjectId::MusicArtist("Band".into())), alone(&album)] {
            has(&xml, &["<dc:date>1977-01-01</dc:date><upnp:artist>Band</upnp:artist><dc:creator>Band</dc:creator>"]);
        }
        for xml in [listed(&album), alone(&item(&album))] {
            has(&xml, &[
                "<upnp:artist>Singer</upnp:artist>",
                "<upnp:artist role=\"AlbumArtist\">Band</upnp:artist>",
                "<upnp:genre>Rock</upnp:genre>",
            ]);
            assert!(!xml.contains("escription"), "{xml}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
