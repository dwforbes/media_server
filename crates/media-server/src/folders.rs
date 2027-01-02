//! Pictures and descriptions for the folders that only sort things — "By
//! Genre", "1990s", a director, a music genre — which have none of their
//! own. Both are made of what is in them: a fan of posters with the
//! folder's name (collage.rs), and a line such as "95 films, 1941–2026,
//! including The Godfather and Se7en".
//!
//! Which posters: the best rated, another few each week, and no film twice
//! among the folders listed together. "Recently Added" has the newest. An
//! image of the user's own, in the artwork folder, goes before all that,
//! and a director's portrait, which media-enrich fetches, before the films.
//!
//! A picture is drawn when first asked for and kept on disk. Its address
//! carries a version made from everything that is on it, so players may
//! hold on to one for good: another picture has another address.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use axum::extract::{Path as UrlPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use media_db::queries::art::{self, Work, Works};
use media_db::queries::{files, movies, music, tv};
use media_db::{paths, BrowseItem, MediaKind};
use rusqlite::Connection;

use crate::collage::{self, Shape, FAN};
use crate::http::AppState;
use crate::objectid::ObjectId;
use crate::tree::{self, Entry, RATING_BUCKETS};

/// The best rated films of a folder that take turns on its picture.
const TOP: usize = 12;
/// A drawn picture is thrown away at this age; one still in use is drawn
/// again when next asked for.
const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);

/// The server's part in this, as AppState holds it.
pub struct Studio {
    plans: Mutex<crate::counts::Cache<Folder>>,
    /// Where drawn pictures are kept.
    drawn: PathBuf,
    /// Where the user's own are.
    own: PathBuf,
    /// Where the directors' portraits are.
    portraits: PathBuf,
    /// Each drawing holds a few decoded posters, and takes a core.
    drawing: tokio::sync::Semaphore,
}

impl Studio {
    /// `beside`: the catalog's directory. `own`: the configured one.
    pub fn new(beside: &Path, own: Option<PathBuf>) -> Self {
        let drawn = beside.join("folder-art");
        let _ = std::fs::create_dir_all(&drawn);
        Self {
            plans: Default::default(),
            drawn,
            own: own.unwrap_or_else(|| beside.join("artwork")),
            portraits: beside.join(paths::PORTRAITS),
            drawing: tokio::sync::Semaphore::new(2),
        }
    }

    /// When the last of the portraits came, if no more have for a while:
    /// they come without a change of the catalog, one by one.
    pub fn portraits_since(&self) -> Option<SystemTime> {
        let last = std::fs::metadata(&self.portraits).and_then(|m| m.modified()).ok()?;
        last.elapsed().is_ok_and(|age| age > Duration::from_secs(20)).then_some(last)
    }

    /// Delete the drawings that have had their time.
    pub fn prune(&self) {
        for entry in std::fs::read_dir(&self.drawn).into_iter().flatten().flatten() {
            let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > KEEP));
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Weeks since 1970, turning over on Mondays.
pub fn week() -> u64 {
    week_of(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
}

fn week_of(since_1970: Duration) -> u64 {
    // The first of January 1970 was a Thursday.
    (since_1970.as_secs() / 86_400 + 3) / 7
}

/// What one folder is shown with.
#[derive(Clone, Debug, Default)]
pub struct Folder {
    title: String,
    /// Goes in front of the pictures.
    portrait: Option<Image>,
    /// Files whose art is on the picture, and its versions; front first.
    pictures: Vec<(i64, i64)>,
    about: Option<String>,
    shape: Shape,
    /// False for a directory holding one film or show: that one's poster
    /// is its picture as it is.
    fanned: bool,
}

impl Folder {
    fn version(&self) -> String {
        let portrait = self.portrait.as_ref().map_or("", |p| &p.version);
        digest(&format!("{} {:?} {portrait} {:?} {}", collage::STYLE, self.shape, self.pictures, self.title))
    }

    fn drawable(&self) -> bool {
        self.fanned && (self.portrait.is_some() || !self.pictures.is_empty() || collage::can_write(&self.title))
    }

    /// With the portrait there is of a director, by now.
    fn with_portrait(&self, portraits: &HashMap<String, Image>) -> Folder {
        let mut folder = self.clone();
        folder.portrait = file_key(&folder.title).and_then(|name| portraits.get(&name)).cloned();
        if folder.portrait.is_some() {
            folder.pictures.truncate(FAN - 1);
        }
        folder
    }
}

/// Sixteen hex digits, the same ones every time.
fn digest(of: &str) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, of.as_bytes());
    hash.as_ref()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// A title as a file name in lower case, which is how images are found.
fn file_key(title: &str) -> Option<String> {
    paths::file_name_for(title).map(|name| name.to_lowercase())
}

/// An image file put on disk for a folder.
#[derive(Clone, Debug)]
struct Image {
    path: PathBuf,
    version: String,
}

/// The images in a directory by lower-case name without extension, those
/// in a directory under it as "directory/name". Read each time: it is
/// small and on a local disk, and a new image should show at once.
fn images_in(dir: &Path) -> HashMap<String, Image> {
    fn read(dir: &Path, prefix: &str, out: &mut HashMap<String, Image>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            // Followed through links, unlike DirEntry::metadata.
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            let part = |p: Option<&std::ffi::OsStr>| p.map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
            if meta.is_dir() {
                if prefix.is_empty() {
                    read(&path, &format!("{}/", part(path.file_name())), out);
                }
            } else if matches!(part(path.extension()).as_str(), "jpg" | "jpeg" | "png") {
                let version = digest(&format!("{} {} {:?}", path.display(), meta.len(), meta.modified().ok()));
                out.insert(format!("{prefix}{}", part(path.file_stem())), Image { path, version });
            }
        }
    }
    let mut out = HashMap::new();
    read(dir, "", &mut out);
    out
}

/// The user's image for a folder: of its section first ("Movies/Crime"),
/// else any folder's of that name ("Crime").
fn own_for<'a>(images: &'a HashMap<String, Image>, id: &str, title: &str) -> Option<&'a Image> {
    let name = file_key(title).filter(|_| !images.is_empty())?;
    let section = match id.split_once(':') {
        Some(("mv", _)) => "movies/",
        Some(("mu", _)) => "music/",
        Some(("tv", _)) => "tv shows/",
        _ => "",
    };
    images.get(&format!("{section}{name}")).or_else(|| images.get(&name))
}

/// Give the children of `parent` their pictures and descriptions, those of
/// them that only sort things.
pub fn decorate(state: &AppState, conn: &Connection, parent: &ObjectId, entries: &mut [Entry]) {
    let plan = plan(state, conn, parent, Some(entries));
    dress(state, &plan, entries);
}

/// The same for a container on its own.
pub fn decorate_one(state: &AppState, conn: &Connection, entry: &mut Entry) {
    let Entry::Container { id, parent, .. } = entry else { return };
    if let Some(parent) = ObjectId::parse(parent).filter(|_| id != parent) {
        let plan = plan(state, conn, &parent, None);
        dress(state, &plan, std::slice::from_mut(entry));
    }
}

fn dress(state: &AppState, plan: &HashMap<String, Folder>, entries: &mut [Entry]) {
    if plan.is_empty() {
        return;
    }
    let images = images_in(&state.studio.own);
    let portraits = portraits_for(state, plan.keys().next());
    for entry in entries {
        let Entry::Container { id, title, art_item, picture, about, .. } = entry else { continue };
        let Some(folder) = plan.get(id.as_str()) else { continue };
        if about.plot.is_none() {
            about.plot = folder.about.clone();
        }
        let folder = folder.with_portrait(&portraits);
        if let Some(own) = own_for(&images, id, title) {
            *picture = Some(address(id, &own.version));
        } else if folder.drawable() {
            *picture = Some(address(id, &folder.version()));
        } else {
            *art_item = art_item.or(folder.pictures.first().map(|(file, _)| *file));
        }
    }
}

/// The portraits there are, when the folders are directors', which one of
/// their ids tells.
fn portraits_for(state: &AppState, id: Option<&String>) -> HashMap<String, Image> {
    match id.and_then(|id| ObjectId::parse(id)) {
        Some(ObjectId::MoviesDirector(_)) => images_in(&state.studio.portraits),
        _ => HashMap::new(),
    }
}

fn address(id: &str, version: &str) -> String {
    format!("/folder-art/{id}/{version}.jpg")
}

/// What each child of `parent` is shown with, by id, from the cache or
/// worked out now; `entries` are those children, if listed already.
fn plan(
    state: &AppState,
    conn: &Connection,
    parent: &ObjectId,
    entries: Option<&[Entry]>,
) -> Arc<HashMap<String, Folder>> {
    use ObjectId::*;
    let sorts = matches!(
        parent,
        Root | Movies | MoviesByYear | MoviesByDecade | MoviesByGenre | MoviesByDirector | MoviesByRating
            | MoviesByFranchise | MoviesFolders | Music | MusicArtists | MusicByGenre | MusicFolders | Tv | TvFolders | Dir { .. }
    );
    if !sorts {
        return Default::default();
    }
    let generation = state.update_id.load(Ordering::Relaxed);
    state.studio.plans.lock().unwrap().get(generation, parent.to_id(), || {
        let listed = || -> Result<HashMap<String, String>> {
            let list;
            let entries = match entries {
                Some(entries) => entries,
                None => {
                    list = tree::browse_children(conn, parent, state.recent_count)?;
                    &list
                }
            };
            Ok(entries
                .iter()
                .filter_map(|e| match e {
                    Entry::Container { id, title, .. } => Some((id.clone(), title.clone())),
                    Entry::Item { .. } => None,
                })
                .collect())
        };
        listed().and_then(|titles| work_out(conn, parent, &titles, state.recent_count, week())).unwrap_or_else(|err| {
            tracing::warn!("choosing pictures for the folders of {}: {err:#}", parent.to_id());
            HashMap::new()
        })
    })
}

/// What is in one folder, as indexes into the works.
struct Pool {
    id: String,
    works: Vec<usize>,
    /// Shown as it comes, newest first, rather than the best of it.
    newest: bool,
}

fn work_out(
    conn: &Connection,
    parent: &ObjectId,
    titles: &HashMap<String, String>,
    recent_count: usize,
    week: u64,
) -> Result<HashMap<String, Folder>> {
    let (works, mut pools) = pools(conn, parent, recent_count)?;
    pools.retain(|p| titles.contains_key(&p.id));
    // In the same order whatever the maps they came from had.
    pools.sort_by(|a, b| a.id.cmp(&b.id));
    let chosen = choose(&works.list, &pools, week);
    let on_disk = matches!(parent, ObjectId::Dir { .. } | ObjectId::MoviesFolders | ObjectId::MusicFolders | ObjectId::TvFolders);
    Ok(pools
        .iter()
        .zip(chosen)
        .map(|(pool, picks)| {
            let covers = match pool.works.first() {
                Some(w) => works.list[*w].kind == MediaKind::Music,
                None => pool.id.starts_with("mu"),
            };
            // A directory of one thing is that thing; one with no picture
            // in it is left to look like a directory.
            let fanned = !on_disk || (pool.works.len() > 1 && !picks.is_empty());
            let folder = Folder {
                title: titles[&pool.id].clone(),
                portrait: None,
                pictures: picks.iter().filter_map(|w| works.list[*w].art).collect(),
                about: if on_disk && pool.works.len() == 1 { None } else { describe(&works.list, &pool.works, &picks) },
                shape: Shape { square: covers && *parent != ObjectId::Root, covers },
                fanned,
            };
            (pool.id.clone(), folder)
        })
        .collect())
}

/// What is in each folder under `parent`.
fn pools(conn: &Connection, parent: &ObjectId, recent_count: usize) -> Result<(Works, Vec<Pool>)> {
    use ObjectId::*;
    let mut works = Works::default();
    let kinds: &[MediaKind] = match parent {
        Root => &[MediaKind::Movies, MediaKind::Music, MediaKind::Tv],
        Music | MusicArtists | MusicByGenre | MusicFolders => &[MediaKind::Music],
        Tv | TvFolders => &[MediaKind::Tv],
        Dir { root_id, .. } => match files::get_root(conn, *root_id)?.map(|r| r.kind) {
            Some(MediaKind::Movies) => &[MediaKind::Movies],
            Some(MediaKind::Music) => &[MediaKind::Music],
            Some(MediaKind::Tv) => &[MediaKind::Tv],
            None => &[],
        },
        _ => &[MediaKind::Movies],
    };
    for kind in kinds {
        works.load(conn, *kind)?;
    }
    let pool = |id: ObjectId, works: Vec<usize>| Pool { id: id.to_id(), works, newest: false };
    let latest = |id: ObjectId, works: Vec<usize>| Pool { id: id.to_id(), works, newest: true };
    let ids = |items: Vec<BrowseItem>| items.into_iter().map(|i| i.file_id);
    let which = |wanted: &dyn Fn(&Work) -> bool| -> Vec<usize> {
        (0..works.list.len()).filter(|i| wanted(&works.list[*i])).collect()
    };
    let all = || which(&|_| true);
    let pools = match parent {
        Root => [(Movies, MediaKind::Movies), (Music, MediaKind::Music), (Tv, MediaKind::Tv)]
            .map(|(id, kind)| pool(id, which(&|w| w.kind == kind)))
            .into(),
        Movies => {
            let dated = || which(&|w| w.year.is_some());
            vec![
                pool(MoviesAll, all()),
                latest(MoviesRecent, works.of(ids(movies::recent(conn, recent_count)?))),
                pool(MoviesUhd, works.of(ids(movies::uhd(conn)?))),
                pool(MoviesByYear, dated()),
                pool(MoviesByDecade, dated()),
                pool(MoviesByGenre, works.of(art::by_movie_genre(conn)?.into_values().flatten())),
                pool(MoviesByDirector, works.of(art::by_director(conn)?.into_values().flatten())),
                pool(MoviesByFranchise, franchises(conn, &works)?.into_iter().flat_map(|p| p.works).collect()),
                pool(MoviesByRating, all()),
                pool(MoviesFolders, all()),
            ]
        }
        MoviesByYear | MoviesByDecade => {
            let by_year = *parent == MoviesByYear;
            let mut groups: HashMap<i64, Vec<usize>> = HashMap::new();
            for (i, work) in works.list.iter().enumerate() {
                if let Some(year) = work.year {
                    groups.entry(if by_year { year } else { year / 10 * 10 }).or_default().push(i);
                }
            }
            groups.into_iter().map(|(y, list)| pool(if by_year { MoviesYear(y) } else { MoviesDecade(y) }, list)).collect()
        }
        MoviesByGenre => grouped(&works, art::by_movie_genre(conn)?, MoviesGenre),
        MoviesByDirector => grouped(&works, art::by_director(conn)?, MoviesDirector),
        MoviesByFranchise => franchises(conn, &works)?,
        MoviesByRating => {
            let bucket = |w: &Work| match w.rating {
                Some(r) => RATING_BUCKETS.iter().position(|(_, lo, hi)| (*lo..*hi).contains(&r)),
                None => Some(RATING_BUCKETS.len()),
            };
            (0..=RATING_BUCKETS.len()).map(|b| pool(MoviesRating(b), which(&|w| bucket(w) == Some(b)))).collect()
        }
        Music => vec![
            latest(MusicRecent, works.of(ids(music::recent(conn, recent_count)?))),
            pool(MusicArtists, all()),
            pool(MusicAlbums, all()),
            pool(MusicByGenre, works.of(art::by_music_genre(conn)?.into_values().flatten())),
            pool(MusicFolders, all()),
        ],
        MusicArtists => grouped(&works, art::by_artist(conn)?, MusicArtist),
        MusicByGenre => grouped(&works, art::by_music_genre(conn)?, MusicGenre),
        Tv => vec![
            latest(TvRecent, works.of(ids(tv::recent(conn, recent_count)?))),
            pool(TvUhd, works.of(ids(tv::uhd(conn)?))),
            pool(TvFolders, all()),
        ],
        MoviesFolders | MusicFolders | TvFolders => {
            let mut out = Vec::new();
            for root in files::roots_of_kind(conn, kinds[0])? {
                let files = art::paths(conn, root.id)?.into_iter().map(|(file, _)| file);
                out.push(pool(Dir { root_id: root.id, rel_dir: String::new() }, works.of(files)));
            }
            out
        }
        Dir { root_id, rel_dir } => {
            let prefix = if rel_dir.is_empty() { String::new() } else { format!("{rel_dir}/") };
            let mut groups: HashMap<String, Vec<i64>> = HashMap::new();
            for (file, path) in art::paths(conn, *root_id)? {
                if let Some((child, _)) = path.strip_prefix(&prefix).and_then(|rest| rest.split_once('/')) {
                    groups.entry(child.to_string()).or_default().push(file);
                }
            }
            grouped(&works, groups, |child| Dir { root_id: *root_id, rel_dir: format!("{prefix}{child}") })
        }
        _ => Vec::new(),
    };
    Ok((works, pools))
}

/// The franchises as they are listed, each with its films.
fn franchises(conn: &Connection, works: &Works) -> Result<Vec<Pool>> {
    let mut members = art::by_franchise(conn)?;
    let listed = movies::franchises(conn)?.into_iter().map(|(name, _)| {
        let films = works.of(members.remove(&name.to_ascii_lowercase()).unwrap_or_default());
        Pool { id: ObjectId::MoviesFranchise(name).to_id(), works: films, newest: false }
    });
    Ok(listed.collect())
}

fn grouped<K>(works: &Works, groups: HashMap<K, Vec<i64>>, id: impl Fn(K) -> ObjectId) -> Vec<Pool> {
    groups
        .into_iter()
        .map(|(key, files)| Pool { id: id(key).to_id(), works: works.of(files), newest: false })
        .collect()
}

/// A folder's works best rated first; equals by title, whatever order the
/// pool had.
fn best_first(works: &[Work], pool: &[usize]) -> Vec<usize> {
    let mut list = pool.to_vec();
    list.sort_by(|a, b| {
        let rating = |i: &usize| works[*i].rating.unwrap_or(-1.0);
        rating(b).total_cmp(&rating(a)).then(a.cmp(b))
    });
    list
}

/// The works on each folder's picture, front one first. Folders with the
/// least to choose from go first, so that none is left with what the big
/// ones didn't take; only where everything in a folder is taken does it
/// show something a second time.
fn choose(works: &[Work], pools: &[Pool], week: u64) -> Vec<Vec<usize>> {
    let pictured: Vec<Vec<usize>> = pools
        .iter()
        .map(|p| {
            let mut list = if p.newest { p.works.clone() } else { best_first(works, &p.works) };
            list.retain(|w| works[*w].art.is_some());
            list
        })
        .collect();
    let mut order: Vec<usize> = (0..pools.len()).collect();
    order.sort_by_key(|i| (!pools[*i].newest, pictured[*i].len()));
    let mut used: HashSet<usize> = HashSet::new();
    let mut out = vec![Vec::new(); pools.len()];
    for i in order {
        let mut from: Vec<usize> = pictured[i].iter().copied().filter(|w| !used.contains(w)).collect();
        if from.is_empty() {
            from = pictured[i].clone();
        }
        from.truncate(TOP);
        if from.is_empty() {
            continue;
        }
        // All new ones each week, or another in front when these are all.
        let step = if from.len() > FAN { FAN as u64 } else { 1 };
        let turn = if pools[i].newest { 0 } else { (week * step % from.len() as u64) as usize };
        out[i] = (0..from.len().min(FAN)).map(|k| from[(turn + k) % from.len()]).collect();
        used.extend(&out[i]);
    }
    out
}

/// A line on what is in a folder: all of it in order of release if that is
/// three at most, else how much, naming what is on its picture.
fn describe(works: &[Work], pool: &[usize], picks: &[usize]) -> Option<String> {
    let noun = match works[*pool.first()?].kind {
        MediaKind::Movies => "films",
        MediaKind::Tv => "series",
        MediaKind::Music => "albums",
    };
    let mut named: Vec<usize> = picks.to_vec();
    named.extend(best_first(works, pool).into_iter().filter(|w| !picks.contains(w)));
    if pool.len() <= 3 {
        named.sort_by_key(|w| (works[*w].year.is_none(), works[*w].year, *w));
    }
    let named: Vec<&str> = named.iter().map(|w| works[*w].title.as_str()).filter(|t| *t != "Unknown Album").collect();
    let years = || pool.iter().filter_map(|w| works[*w].year);
    Some(match (pool.len(), named.as_slice()) {
        (1, [only]) => match years().next() {
            Some(year) => format!("{only} ({year})"),
            None => only.to_string(),
        },
        (1, _) => return None,
        (2, [a, b]) => format!("{a} and {b}"),
        (3, [a, b, c]) => format!("{a}, {b} and {c}"),
        (n, named) => {
            let mut line = format!("{n} {noun}");
            if let (Some(from), Some(to)) = (years().min(), years().max()) {
                if from != to {
                    line.push_str(&format!(", {from}–{to}"));
                }
            }
            if let [a, b, ..] = named {
                line.push_str(&format!(", including {a} and {b}"));
            }
            line
        }
    })
}

/// GET /folder-art/{id}/{version}.jpg
pub async fn serve(
    State(state): State<Arc<AppState>>,
    UrlPath((id, file)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(node) = ObjectId::parse(&id) else { return StatusCode::NOT_FOUND.into_response() };
    let found = {
        let conn = state.db.lock().await;
        find(&state, &conn, &node)
    };
    let Some((folder, own)) = found else { return StatusCode::NOT_FOUND.into_response() };
    let version = own.as_ref().map_or_else(|| folder.version(), |o| o.version.clone());
    let asked = file.split('.').next() == Some(version.as_str());
    let etag = format!("\"{version}\"");
    if crate::http::has_copy(&headers, &etag) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag), (header::CACHE_CONTROL, caching(asked))]).into_response();
    }
    if let Some(own) = own {
        let read = tokio::task::spawn_blocking(move || crate::http::read_art(files::ArtSource::File(own.path))).await;
        match read {
            Ok(Ok((bytes, mime))) => return picture(bytes, &mime, etag, asked),
            Ok(Err(err)) => tracing::warn!("own artwork for {:?}: {err:#}", folder.title),
            Err(err) => tracing::warn!("own artwork task failed: {err}"),
        }
        // What it would have without one, until the file can be read.
        return match drawn(&state, &folder).await {
            Some((bytes, _)) => passing(bytes),
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
    match drawn(&state, &folder).await {
        Some((bytes, true)) => picture(bytes, "image/jpeg", etag, asked),
        Some((bytes, false)) => passing(bytes),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// For good when it is the version asked for; an address from an old
/// listing gets today's picture, and may ask again.
fn caching(asked: bool) -> String {
    if asked { "public, max-age=31536000, immutable" } else { "public, max-age=3600" }.to_string()
}

fn picture(bytes: Vec<u8>, mime: &str, etag: String, asked: bool) -> Response {
    let headers = [(header::CONTENT_TYPE, mime.to_string()), (header::ETAG, etag), (header::CACHE_CONTROL, caching(asked))];
    (headers, bytes).into_response()
}

/// A picture that is not what it should be, so nobody is to keep it.
fn passing(bytes: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")], bytes).into_response()
}

fn find(state: &AppState, conn: &Connection, node: &ObjectId) -> Option<(Folder, Option<Image>)> {
    let Ok(Entry::Container { id, parent, .. }) = tree::browse_metadata(conn, node) else { return None };
    let folder = plan(state, conn, &ObjectId::parse(&parent)?, None).get(&id)?.with_portrait(&portraits_for(state, Some(&id)));
    let own = own_for(&images_in(&state.studio.own), &id, &folder.title).cloned();
    (own.is_some() || folder.drawable()).then_some((folder, own))
}

/// The folder's picture, from disk or drawn now, and whether it is whole:
/// with a drive asleep or a poster being replaced, it is drawn with what
/// can be read, and not kept.
async fn drawn(state: &AppState, folder: &Folder) -> Option<(Vec<u8>, bool)> {
    if !folder.drawable() {
        return None;
    }
    let kept = state.studio.drawn.join(format!("{}.jpg", folder.version()));
    if let Ok(bytes) = tokio::fs::read(&kept).await {
        return Some((bytes, true));
    }
    let _permit = state.studio.drawing.acquire().await.ok()?;
    // Another request may have drawn it while this one waited.
    if let Ok(bytes) = tokio::fs::read(&kept).await {
        return Some((bytes, true));
    }
    let sources: Vec<_> = {
        let conn = state.db.lock().await;
        let portrait = folder.portrait.iter().map(|p| Ok(Some(files::ArtSource::File(p.path.clone()))));
        portrait.chain(folder.pictures.iter().map(|(file, _)| files::art_source(&conn, *file))).collect()
    };
    let folder = folder.clone();
    let task = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, bool)> {
        let mut whole = true;
        let mut pictures = Vec::new();
        for source in sources {
            match source.and_then(|s| s.map(crate::http::read_art).transpose()) {
                // One that is no picture after all never will be.
                Ok(Some((bytes, _))) => pictures.extend(crate::http::decode_art(&bytes)),
                Ok(None) => whole = false,
                Err(err) => {
                    tracing::warn!("a poster for folder {:?}: {err:#}", folder.title);
                    whole = false;
                }
            }
        }
        let bytes = collage::draw(&pictures, &folder.title, folder.shape)?;
        if whole {
            if let Err(err) = keep(&kept, &bytes) {
                tracing::warn!("keeping {}: {err}", kept.display());
            }
        }
        Ok((bytes, whole))
    });
    match task.await {
        Ok(Ok(result)) => Some(result),
        Ok(Err(err)) => {
            tracing::warn!("drawing a folder's picture: {err:#}");
            None
        }
        Err(err) => {
            tracing::warn!("drawing task failed: {err}");
            None
        }
    }
}

/// Write a picture so that no reader ever finds half of one.
fn keep(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let part = path.with_extension(format!("{}-{}.part", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&part, bytes)?;
    std::fs::rename(&part, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use media_db::{Billing, TechInfo};

    fn works(ratings: &[Option<f64>]) -> Vec<Work> {
        let film = |(i, rating): (usize, &Option<f64>)| Work {
            kind: MediaKind::Movies,
            title: format!("Film {i}"),
            year: Some(1990 + i as i64),
            rating: *rating,
            art: Some((i as i64, 1)),
        };
        ratings.iter().enumerate().map(film).collect()
    }

    fn pool(works: &[usize]) -> Pool {
        Pool { id: String::new(), works: works.to_vec(), newest: false }
    }

    #[test]
    fn neighbours_share_no_film_unless_one_has_nothing_else() {
        let films = works(&[Some(9.0), Some(8.0), Some(7.0), Some(6.0), Some(5.0), None, Some(8.5)]);
        let all: Vec<usize> = (0..7).collect();
        // The small ones have the first say, however good the film is.
        let chosen = choose(&films, &[pool(&all), pool(&[0]), pool(&[0]), pool(&[0, 1])], 0);
        assert_eq!(chosen, [vec![6, 2, 3], vec![0], vec![0], vec![1]]);
        // The newest keep their order and go before all.
        let recent = Pool { newest: true, ..pool(&[5, 4, 0, 1]) };
        assert_eq!(choose(&films, &[pool(&all), recent], 3)[1], [5, 4, 0]);
        // No picture, nothing to show.
        let mut bare = films.clone();
        bare[0].art = None;
        assert_eq!(choose(&bare, &[pool(&[0]), pool(&[])], 0), [vec![], vec![]] as [Vec<usize>; 2]);
    }

    #[test]
    fn the_best_take_turns_by_the_week() {
        let films = works(&(0..20).map(|i| Some(9.0 - 0.1 * i as f64)).collect::<Vec<_>>());
        let all: Vec<usize> = (0..20).collect();
        let on = |week, list: &[usize]| choose(&films, &[pool(list)], week).remove(0);
        assert_eq!(on(0, &all), [0, 1, 2]);
        assert_eq!(on(1, &all), [3, 4, 5]);
        assert_eq!(on(3, &all), [9, 10, 11]);
        assert_eq!(on(4, &all), [0, 1, 2]);
        // Of three, another is in front; the only one stays.
        assert_eq!((on(0, &[0, 1, 2]), on(1, &[0, 1, 2])), (vec![0, 1, 2], vec![1, 2, 0]));
        assert_eq!(on(1, &[7]), [7]);
    }

    #[test]
    fn weeks_turn_over_on_mondays() {
        let day = |n: u64| week_of(Duration::from_secs(n * 86_400 + 3_600));
        // 2027-01-03 was a Sunday.
        let sunday = 20_821;
        assert_eq!(day(sunday - 6), day(sunday));
        assert_eq!(day(sunday + 1), day(sunday) + 1);
    }

    #[test]
    fn a_folder_is_described_by_what_is_in_it() {
        let mut films = works(&[Some(5.0), Some(9.0), Some(7.0), Some(8.0)]);
        let about = |films: &[Work], pool: &[usize], picks: &[usize]| describe(films, pool, picks);
        assert_eq!(about(&films, &[], &[]), None);
        assert_eq!(about(&films, &[0], &[0]).unwrap(), "Film 0 (1990)");
        assert_eq!(about(&films, &[0, 1], &[1, 0]).unwrap(), "Film 0 and Film 1");
        assert_eq!(about(&films, &[0, 1, 2], &[1]).unwrap(), "Film 0, Film 1 and Film 2");
        // Those on the picture first, then the best.
        assert_eq!(about(&films, &[0, 1, 2, 3], &[2]).unwrap(), "4 films, 1990–1993, including Film 2 and Film 1");
        for film in &mut films {
            film.year = Some(1999);
        }
        assert_eq!(about(&films, &[0, 1, 2, 3], &[]).unwrap(), "4 films, including Film 1 and Film 3");
        for film in &mut films {
            (film.kind, film.title) = (MediaKind::Music, "Unknown Album".into());
        }
        assert_eq!(about(&films, &[0], &[0]), None);
        assert_eq!(about(&films, &[0, 1, 2, 3], &[]).unwrap(), "4 albums");
    }

    /// Two thrillers of one franchise, spelled two ways, and a comedy of
    /// another; with posters but for the comedy. The first has a director.
    fn library(dir: &Path) -> Arc<AppState> {
        let _ = std::fs::remove_dir_all(dir);
        let media = dir.join("films");
        std::fs::create_dir_all(media.join("Heat")).unwrap();
        let mut conn = media_db::open_rw(&dir.join("media.db")).unwrap();
        let root = files::sync_roots(&conn, &[(media.to_string_lossy().into_owned(), MediaKind::Movies)]).unwrap()[0].id;
        let (mut shade, directors) = (0, ["Mann: \"M\"".to_string()]);
        for (path, title, year, genre, rating, franchise) in [
            ("Heat/Heat.mp4", "Heat", 1995, "Thriller", 8.3, "Heists"),
            ("Ronin.mp4", "Ronin", 1998, "Thriller", 7.2, "HEISTS"),
            ("Clue.mp4", "Clue", 1985, "Comedy", 7.2, "Clue"),
        ] {
            let id = files::upsert_pending(&conn, root, path, 1, 1, MediaKind::Movies, "video/mp4").unwrap();
            movies::finalize_movie(
                &mut conn, id, &TechInfo::default(), title, title, Some(year), Some(rating), None, None, Some(franchise),
                &[genre.into()], if title == "Heat" { &directors } else { &[] }, &Billing::default(),
            )
            .unwrap();
            if genre == "Thriller" {
                let art = format!("{title}.jpg");
                shade += 90;
                image::RgbImage::from_pixel(40, 60, image::Rgb([shade; 3])).save(media.join(&art)).unwrap();
                files::record_art(&conn, id, Some(&art)).unwrap();
            }
        }
        crate::http::tests::state_over(conn, dir)
    }

    async fn listed(state: &AppState, parent: &ObjectId) -> Vec<(String, Option<String>, Option<String>)> {
        let conn = state.db.lock().await;
        let mut entries = tree::browse_children(&conn, parent, 25).unwrap();
        decorate(state, &conn, parent, &mut entries);
        let out = entries.iter().filter_map(|e| match e {
            Entry::Container { title, about, .. } => Some((title.clone(), e.picture(), about.plot.clone())),
            Entry::Item { .. } => None,
        });
        out.collect()
    }

    /// Status, caching, type and body of a picture's address.
    async fn fetch(state: &Arc<AppState>, path: &str, etag: Option<&str>) -> (u16, String, String, Vec<u8>) {
        let (id, file) = path.strip_prefix("/folder-art/").unwrap().split_once('/').unwrap();
        let mut headers = HeaderMap::new();
        if let Some(etag) = etag {
            headers.insert(header::IF_NONE_MATCH, etag.parse().unwrap());
        }
        let answer = serve(State(state.clone()), UrlPath((id.into(), file.into())), headers).await;
        let text = |name| answer.headers().get(name).map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        let (status, caching, mime) = (answer.status().as_u16(), text(header::CACHE_CONTROL), text(header::CONTENT_TYPE));
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap().to_vec();
        (status, caching, mime, body)
    }

    #[tokio::test]
    async fn a_folder_gets_a_picture_that_is_drawn_once_and_can_be_replaced() {
        let dir = std::env::temp_dir().join(format!("folder-art-test-{}", std::process::id()));
        let state = library(&dir);
        let genres = listed(&state, &ObjectId::MoviesByGenre).await;
        let [(comedy, plain, clue), (thriller, fan, both)] = genres.as_slice() else { panic!("{genres:?}") };
        assert_eq!((comedy.as_str(), clue.as_deref()), ("Comedy", Some("Clue (1985)")));
        assert_eq!(thriller, "Thriller");
        assert!(both.as_deref().is_some_and(|b| b.contains("Heat") && b.contains("Ronin")), "{both:?}");

        let kept = || std::fs::read_dir(dir.join("folder-art")).unwrap().count();
        for (n, path) in [plain, fan].into_iter().enumerate() {
            let path = path.as_deref().unwrap();
            let (status, caching, mime, body) = fetch(&state, path, None).await;
            assert_eq!((status, mime.as_str()), (200, "image/jpeg"));
            assert!(caching.contains("immutable"), "{caching}");
            let drawn = image::load_from_memory(&body).unwrap();
            assert_eq!((drawn.width(), drawn.height(), kept()), (600, 900, n + 1));
            // From disk from now on, and not at all to who has it.
            assert_eq!(fetch(&state, path, None).await.3, body);
            let version = path.rsplit('/').next().unwrap().trim_end_matches(".jpg");
            assert_eq!(fetch(&state, path, Some(&format!("\"{version}\""))).await.0, 304);
        }
        // An old address has today's picture, for the time being.
        let id = fan.as_deref().unwrap().rsplit_once('/').unwrap().0;
        let (status, caching, ..) = fetch(&state, &format!("{id}/0123456789abcdef.jpg"), None).await;
        assert!(status == 200 && !caching.contains("immutable"), "{status} {caching}");
        for nowhere in ["/folder-art/mv:genre:99/x.jpg", "/folder-art/nonsense/x.jpg", "/folder-art/mv:set/x.jpg", "/folder-art/it:1/x.jpg"] {
            let status = fetch(&state, nowhere, None).await.0;
            assert_eq!(status, if nowhere.contains("mv:set/") { 200 } else { 404 }, "{nowhere}");
        }

        // The folder on its own says the same as its listing.
        {
            let conn = state.db.lock().await;
            let node = ObjectId::parse(id.strip_prefix("/folder-art/").unwrap()).unwrap();
            let mut alone = tree::browse_metadata(&conn, &node).unwrap();
            decorate_one(&state, &conn, &mut alone);
            assert_eq!(&alone.picture(), fan);
        }

        // One's own image goes first: the section's, then any.
        let own = dir.join("artwork");
        std::fs::create_dir_all(own.join("Movies")).unwrap();
        let png = crate::http::tests::encoded(10, 10, image::ImageFormat::Png);
        std::fs::write(own.join("thriller.PNG"), &png).unwrap();
        let mine = listed(&state, &ObjectId::MoviesByGenre).await[1].1.clone().unwrap();
        assert_ne!(Some(&mine), fan.as_ref());
        let (status, caching, mime, body) = fetch(&state, &mine, None).await;
        assert!(status == 200 && caching.contains("immutable") && mime == "image/png" && body == png);
        std::fs::write(own.join("Movies/Thriller.jpg"), b"not an image").unwrap();
        let broken = listed(&state, &ObjectId::MoviesByGenre).await[1].1.clone().unwrap();
        assert_ne!(broken, mine);
        let (status, caching, mime, _) = fetch(&state, &broken, None).await;
        assert_eq!((status, caching.as_str(), mime.as_str()), (200, "no-store", "image/jpeg"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_poster_out_of_reach_is_not_left_out_for_good() {
        let dir = std::env::temp_dir().join(format!("folder-art-reach-test-{}", std::process::id()));
        let state = library(&dir);
        let fan = listed(&state, &ObjectId::MoviesByGenre).await[1].1.clone().unwrap();
        let (here, away) = (dir.join("films/Heat.jpg"), dir.join("films/away"));
        std::fs::rename(&here, &away).unwrap();
        let (status, caching, _, without) = fetch(&state, &fan, None).await;
        assert_eq!((status, caching.as_str()), (200, "no-store"));
        std::fs::rename(&away, &here).unwrap();
        let (status, caching, _, with) = fetch(&state, &fan, None).await;
        assert!(status == 200 && caching.contains("immutable") && with != without);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_director_is_shown_as_soon_as_there_is_a_portrait() {
        let dir = std::env::temp_dir().join(format!("folder-art-portrait-test-{}", std::process::id()));
        let state = library(&dir);
        let shown = || async { listed(&state, &ObjectId::MoviesByDirector).await[0].1.clone().unwrap() };
        let without = shown().await;
        let (_, _, _, film) = fetch(&state, &without, None).await;
        std::fs::create_dir_all(dir.join("portraits")).unwrap();
        // That TMDB had none is not a picture of anybody.
        std::fs::write(dir.join("portraits/Mann- -M-.none"), "").unwrap();
        assert_eq!(shown().await, without);
        image::RgbImage::from_pixel(42, 63, image::Rgb([220, 40, 40])).save(dir.join("portraits/Mann- -M-.jpg")).unwrap();
        let with = shown().await;
        assert_ne!(with, without);
        let (status, caching, _, face) = fetch(&state, &with, None).await;
        assert!(status == 200 && caching.contains("immutable") && face != film);
        let Rgb([r, g, b]) = *image::load_from_memory(&face).unwrap().to_rgb8().get_pixel(250, 380);
        assert!(r > 180 && g < 80 && b < 80, "not in front: {r} {g} {b}");
        // Only directors have one, whatever else goes by the name.
        std::fs::copy(dir.join("portraits/Mann- -M-.jpg"), dir.join("portraits/Thriller.jpg")).unwrap();
        let genre = || async { listed(&state, &ObjectId::MoviesByGenre).await[1].1.clone().unwrap() };
        let before = genre().await;
        std::fs::remove_file(dir.join("portraits/Thriller.jpg")).unwrap();
        assert_eq!(genre().await, before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_franchise_has_its_films_fanned() {
        let dir = std::env::temp_dir().join(format!("folder-art-set-test-{}", std::process::id()));
        let state = library(&dir);
        let franchises = listed(&state, &ObjectId::MoviesByFranchise).await;
        let [(name, picture, about)] = franchises.as_slice() else { panic!("{franchises:?}") };
        assert!(name.eq_ignore_ascii_case("heists"));
        assert_eq!(about.as_deref(), Some("Heat and Ronin"));
        let picture = picture.as_deref().unwrap();
        assert!(picture.starts_with("/folder-art/mv:set:"), "{picture}");
        let (status, caching, mime, _) = fetch(&state, picture, None).await;
        assert!(status == 200 && caching.contains("immutable") && mime == "image/jpeg", "{status} {caching} {mime}");
        // And the folder of them all counts what it lists: not Clue.
        let sections = listed(&state, &ObjectId::Movies).await;
        let all = sections.iter().find(|(title, ..)| title == "By Franchise").unwrap();
        assert_eq!(all.2.as_deref(), Some("Heat and Ronin"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_directory_of_one_film_has_its_poster() {
        let dir = std::env::temp_dir().join(format!("folder-art-dir-test-{}", std::process::id()));
        let state = library(&dir);
        let roots = listed(&state, &ObjectId::MoviesFolders).await;
        assert!(roots[0].1.as_deref().unwrap().starts_with("/folder-art/dir:"), "{roots:?}");
        let root = files::roots_of_kind(&*state.db.lock().await, MediaKind::Movies).unwrap()[0].id;
        let inside = listed(&state, &ObjectId::Dir { root_id: root, rel_dir: String::new() }).await;
        assert_eq!(inside.len(), 1);
        assert!(inside[0].1.as_deref().unwrap().starts_with("/art/") && inside[0].2.is_none(), "{inside:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
