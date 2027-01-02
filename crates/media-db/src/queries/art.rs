//! What a folder that only sorts things can be illustrated with: the
//! library as works — a film, a series, an album — each with the file
//! whose art stands for it, and which files fall under which folder.
//! One light query per kind and per view, never one per folder.

use std::collections::HashMap;

use anyhow::Result;
use rusqlite::types::FromSql;
use rusqlite::Connection;

use crate::models::MediaKind;
use crate::queries::music::DISPLAY_ARTIST;

#[derive(Debug, Clone, PartialEq)]
pub struct Work {
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<i64>,
    pub rating: Option<f64>,
    /// The file whose art stands for it, with its version (the same as
    /// BrowseItem::art_version).
    pub art: Option<(i64, i64)>,
}

/// Works, and which of them each of their files belongs to.
#[derive(Default)]
pub struct Works {
    pub list: Vec<Work>,
    by_file: HashMap<i64, usize>,
}

impl Works {
    /// Add every ready work of a kind, by title. A film's copies are one
    /// work, told apart as the listings do (see merge_movies).
    pub fn load(&mut self, conn: &Connection, kind: MediaKind) -> Result<()> {
        let sql = match kind {
            MediaKind::Movies => "
                SELECT f.id, f.updated_at, f.art IS NOT NULL, m.title, '', m.year, m.rating
                FROM movies m JOIN files f ON f.id = m.file_id
                WHERE f.status = 'ready' ORDER BY m.sort_title COLLATE NOCASE, f.id"
                .to_string(),
            // The first episode's art is the series', as in series_art.
            MediaKind::Tv => "
                SELECT f.id, f.updated_at, f.art IS NOT NULL, t.series, '',
                       CAST(substr(COALESCE(s.premiered, t.aired), 1, 4) AS INTEGER), s.rating
                FROM tv_episodes t JOIN files f ON f.id = t.file_id
                LEFT JOIN tv_series s ON s.name = t.series
                WHERE f.status = 'ready' ORDER BY t.series COLLATE NOCASE, t.season, t.episode, f.id"
                .to_string(),
            MediaKind::Music => format!(
                "SELECT f.id, f.updated_at, f.art IS NOT NULL, COALESCE(mu.album, 'Unknown Album') AS al,
                        {DISPLAY_ARTIST}, mu.year, NULL
                 FROM music_tracks mu JOIN files f ON f.id = mu.file_id
                 WHERE f.status = 'ready' ORDER BY al COLLATE NOCASE, mu.track_no, f.id"
            ),
        };
        let mut seen: HashMap<(String, String, Option<i64>), usize> = HashMap::new();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let (file, version, has_art): (i64, i64, bool) = (row.get(0)?, row.get(1)?, row.get(2)?);
            let (title, by): (String, String) = (row.get(3)?, row.get(4)?);
            let year = row.get::<_, Option<i64>>(5)?.filter(|y| (1801..2200).contains(y));
            let rating: Option<f64> = row.get(6)?;
            let key = match kind {
                MediaKind::Movies => (title.to_lowercase(), by, year),
                MediaKind::Tv => (title.to_lowercase(), by, None),
                MediaKind::Music => (title.clone(), by, None),
            };
            let index = *seen.entry(key).or_insert_with(|| {
                self.list.push(Work { kind, title, year: None, rating: None, art: None });
                self.list.len() - 1
            });
            let work = &mut self.list[index];
            work.year = work.year.into_iter().chain(year).min();
            work.rating = work.rating.or(rating);
            work.art = work.art.or(has_art.then_some((file, version)));
            self.by_file.insert(file, index);
        }
        Ok(())
    }

    /// The works these files belong to, each once, in the files' order.
    pub fn of(&self, files: impl IntoIterator<Item = i64>) -> Vec<usize> {
        let mut out = Vec::new();
        let mut had = std::collections::HashSet::new();
        out.extend(files.into_iter().filter_map(|f| self.by_file.get(&f).copied()).filter(|w| had.insert(*w)));
        out
    }
}

/// The files under each of a view's folders.
type Members<K> = HashMap<K, Vec<i64>>;

fn members<K: FromSql + Eq + std::hash::Hash>(conn: &Connection, sql: &str) -> Result<Members<K>> {
    let mut out: Members<K> = HashMap::new();
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        out.entry(row.get(0)?).or_default().push(row.get(1)?);
    }
    Ok(out)
}

pub fn by_movie_genre(conn: &Connection) -> Result<Members<i64>> {
    members(conn, "SELECT genre_id, file_id FROM movie_genres ORDER BY file_id")
}

pub fn by_director(conn: &Connection) -> Result<Members<i64>> {
    members(conn, "SELECT director_id, file_id FROM movie_directors ORDER BY file_id")
}

pub fn by_music_genre(conn: &Connection) -> Result<Members<i64>> {
    members(conn, "SELECT genre_id, file_id FROM track_genres ORDER BY file_id")
}

pub fn by_artist(conn: &Connection) -> Result<Members<String>> {
    members(conn, &format!("SELECT {DISPLAY_ARTIST}, mu.file_id FROM music_tracks mu ORDER BY mu.file_id"))
}

/// By the franchise's name in (ASCII) lower case, as the listing takes two
/// spellings for one. Also those the listing leaves out for having one film.
pub fn by_franchise(conn: &Connection) -> Result<Members<String>> {
    members(conn, "SELECT lower(collection), file_id FROM movies WHERE collection != '' ORDER BY file_id")
}

/// Every ready file under a source root, with its path there.
pub fn paths(conn: &Connection, root_id: i64) -> Result<Vec<(i64, String)>> {
    let mut stmt =
        conn.prepare("SELECT id, rel_path FROM files WHERE status = 'ready' AND root_id = ?1 ORDER BY rel_path")?;
    let rows = stmt.query_map([root_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::files;

    #[test]
    fn copies_episodes_and_tracks_are_one_work_each() {
        let dir = std::env::temp_dir().join(format!("media-db-arttest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = crate::open_rw(&dir.join("media.db")).unwrap();
        let kinds = [("/f", MediaKind::Movies), ("/t", MediaKind::Tv), ("/m", MediaKind::Music)];
        let roots = files::sync_roots(&conn, &kinds.map(|(p, k)| (p.to_string(), k))).unwrap();
        let add = |kind: MediaKind, name: &str, art: Option<&str>| {
            let root = roots.iter().find(|r| r.kind == kind).unwrap().id;
            let id = files::upsert_pending(&conn, root, name, 1, 1, kind, "video/mp4").unwrap();
            files::record_art(&conn, id, art).unwrap();
            files::mark_ready(&conn, id).unwrap();
            conn.execute("UPDATE files SET updated_at = 1000 + id", []).unwrap();
            id
        };
        let film = |name: &str, year: i64, rating: Option<f64>, art: Option<&str>| {
            let id = add(MediaKind::Movies, &format!("{name} {year} {}.mp4", art.is_some()), art);
            conn.execute("INSERT INTO movies(file_id, title, sort_title, year, rating) VALUES (?1, ?2, ?2, ?3, ?4)", (id, name, year, rating))
                .unwrap();
            id
        };
        let hd = film("Heat", 1995, Some(8.3), None);
        let uhd = film("heat", 1995, None, Some("heat.jpg"));
        let other = film("Heat", 1986, None, None);
        let episode = |series: &str, n: i64, aired: &str, art: Option<&str>| {
            let id = add(MediaKind::Tv, &format!("{series} {n}.mp4"), art);
            conn.execute("INSERT INTO tv_episodes(file_id, series, season, episode, title, aired) VALUES (?1, ?2, 1, ?3, 'x', ?4)", (id, series, n, aired))
                .unwrap();
            id
        };
        episode("Show", 2, "2001-02-03", Some("b.jpg"));
        let first = episode("SHOW", 1, "2000-10-15", Some("a.jpg"));
        let track = |artist: &str, album: Option<&str>| {
            let id = add(MediaKind::Music, &format!("{artist} {album:?}.mp3"), None);
            conn.execute("INSERT INTO music_tracks(file_id, title, artist, album) VALUES (?1, 'x', ?2, ?3)", (id, artist, album)).unwrap();
            id
        };
        let tracks = [track("One", Some("Hits")), track("Two", Some("Hits")), track("Two", None)];

        let mut works = Works::default();
        for (_, kind) in kinds {
            works.load(&conn, kind).unwrap();
        }
        let find = |file: i64| &works.list[works.of([file])[0]];
        assert_eq!(works.list.len(), 2 + 1 + 3);
        assert_eq!(find(hd), find(uhd));
        assert_eq!((find(hd).rating, find(hd).year, find(hd).art), (Some(8.3), Some(1995), Some((uhd, 1000 + uhd))));
        assert_eq!((find(other).year, find(other).art), (Some(1986), None));
        assert_eq!((find(first).year, find(first).art), (Some(2000), Some((first, 1000 + first))));
        assert_eq!(find(tracks[2]).title, "Unknown Album");
        // Each once, in the order of the files, and no file it doesn't know.
        assert_eq!(works.of([other, hd, 999, uhd]).len(), 2);
        assert_eq!(works.list[works.of([other, hd])[0]].year, Some(1986));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
