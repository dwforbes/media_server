pub mod art;
pub mod counts;
pub mod files;
pub mod movies;
pub mod music;
pub mod segments;
pub mod tv;

use std::collections::HashMap;
use std::hash::Hash;

use anyhow::Result;
use rusqlite::{Connection, Row};

use crate::models::{Billing, BrowseItem, StreamInfo};

/// The files columns behind StreamInfo, for the end of an item SELECT;
/// `streams_from_row` reads them back from the index of the first. A macro
/// because concat! takes only literals, and the SELECTs are constants.
macro_rules! stream_columns {
    () => {
        "f.video_codec, f.audio_codec, f.audio_channels, f.audio_sample_rate,
           f.audio_bit_depth, f.video_bit_depth, f.dynamic_range, f.audio_languages"
    };
}
pub(crate) use stream_columns;

pub(crate) fn streams_from_row(row: &Row, first: usize) -> rusqlite::Result<StreamInfo> {
    Ok(StreamInfo {
        video_codec: row.get(first)?,
        audio_codec: row.get(first + 1)?,
        audio_channels: row.get(first + 2)?,
        audio_sample_rate: row.get(first + 3)?,
        audio_bit_depth: row.get(first + 4)?,
        video_bit_depth: row.get(first + 5)?,
        dynamic_range: row.get(first + 6)?,
        audio_languages: row.get(first + 7)?,
    })
}

/// The four columns behind Billing, for `billing_from_row` to read back
/// from the index of the first.
pub(crate) fn billing_from_row(row: &Row, first: usize) -> rusqlite::Result<Billing> {
    Ok(Billing::from_columns(
        row.get(first)?,
        row.get(first + 1)?,
        row.get(first + 2)?,
        row.get(first + 3)?,
    ))
}

/// Collapse items sharing a key ("the same movie in several qualities")
/// into one item whose primary is the best rendition and whose extras are
/// kept best-first. First-seen list order is preserved.
pub fn merge_renditions<K: Eq + Hash>(
    items: Vec<BrowseItem>,
    key: impl Fn(&BrowseItem) -> K,
) -> Vec<BrowseItem> {
    let mut out: Vec<BrowseItem> = Vec::new();
    let mut position: HashMap<K, usize> = HashMap::new();
    for item in items {
        let Some(&index) = position.get(&key(&item)) else {
            position.insert(key(&item), out.len());
            out.push(item);
            continue;
        };
        let kept = &mut out[index];
        let incoming = item.primary_rendition();
        if !kept.has_art && item.has_art {
            kept.has_art = true;
            kept.art_file_id = Some(item.art_file_id.unwrap_or(item.file_id));
        }
        // Only one of the copies may have a sidecar.
        kept.imdb_id = kept.imdb_id.take().or(item.imdb_id);
        kept.plot = kept.plot.take().or(item.plot);
        kept.rating = kept.rating.or(item.rating);
        kept.genre = kept.genre.take().or(item.genre);
        kept.director = kept.director.take().or(item.director);
        kept.aired = kept.aired.take().or(item.aired);
        if kept.billing == Billing::default() {
            kept.billing = item.billing;
        }
        if incoming.quality() > kept.primary_rendition().quality() {
            let old_primary = kept.primary_rendition();
            kept.set_primary(incoming);
            kept.renditions.push(old_primary);
        } else {
            kept.renditions.push(incoming);
        }
        kept.renditions.sort_by_key(|r| std::cmp::Reverse(r.quality()));
    }
    out
}

/// Genre (id, name) pairs for one file — movie or music (one of the join
/// tables will match; the other contributes nothing).
pub fn genres_for_file(conn: &Connection, file_id: i64) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT g.id, g.name FROM movie_genres mg JOIN genres g ON g.id = mg.genre_id
          WHERE mg.file_id = ?1
         UNION
         SELECT g.id, g.name FROM track_genres tg JOIN genres g ON g.id = tg.genre_id
          WHERE tg.file_id = ?1
         ORDER BY 2",
    )?;
    let rows = stmt.query_map([file_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Director (id, name) pairs for one file.
pub fn directors_for_file(conn: &Connection, file_id: i64) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT d.id, d.name FROM movie_directors md JOIN directors d ON d.id = md.director_id
          WHERE md.file_id = ?1 ORDER BY d.name",
    )?;
    let rows = stmt.query_map([file_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Find-or-create a genre by name (case-insensitive), returning its id.
pub fn ensure_genre(conn: &Connection, name: &str) -> Result<i64> {
    let name = name.trim();
    conn.execute("INSERT OR IGNORE INTO genres(name) VALUES (?1)", [name])?;
    let id = conn.query_row(
        "SELECT id FROM genres WHERE name = ?1 COLLATE NOCASE",
        [name],
        |r| r.get(0),
    )?;
    Ok(id)
}
