//! The browsing pages: home, the poster walls and lists that mirror the
//! virtual tree, and the banner pages for a series, a season, an artist
//! and an album. The tree's own names and shape stay as UPnP clients see
//! them (see tree.rs); what is here is how a browser shows them.

use std::sync::Arc;

use axum::extract::{Extension, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use media_db::queries::{files, movies, tv};
use media_db::{BrowseItem, MediaKind};
use rusqlite::Connection;

use crate::didl::xml_escape;
use crate::http::{imdb_title_id, is_uhd, long_date, og_meta, request_base_url, scripts_for, AppState, Https};
use crate::objectid::ObjectId;
use crate::profiles::{self, Profile};
use crate::ui::{self, Hero, Tab};
use crate::watch::{self, States};
use crate::{counts, folders, tree};

#[derive(serde::Deserialize, Default)]
pub struct BrowseQuery {
    /// Only what the profile has not seen (film walls).
    #[serde(default)]
    unseen: Option<String>,
}

/// Most tiles in one strip on the home page; "See all" has the rest.
const STRIP: usize = 25;

/// A page's changing part: the banner, if it has one, and what follows.
#[derive(Default)]
struct Content {
    hero: String,
    main: String,
}

/// What every part of a page is drawn from.
struct View<'a> {
    state: &'a AppState,
    conn: &'a Connection,
    profile: Option<&'a Profile>,
    node: &'a ObjectId,
    unseen: bool,
}

pub async fn browse_page(
    State(state): State<Arc<AppState>>,
    Path(oid): Path<String>,
    Query(query): Query<BrowseQuery>,
    headers: HeaderMap,
    https: Option<Extension<Https>>,
) -> Response {
    let Some(node) = ObjectId::parse(&oid) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let profile = watch::current(&state, &headers);
    let conn = state.db.lock().await;
    let (title, parent, art) = match tree::browse_metadata(&conn, &node) {
        Ok(tree::Entry::Container { title, parent, art_item, .. }) => (title, ObjectId::parse(&parent), art_item),
        Ok(tree::Entry::Item { item, .. }) => (item.title, None, None),
        Err(_) => ("Browse".to_string(), None, None),
    };
    let view = View {
        state: &state,
        conn: &conn,
        profile: profile.as_ref(),
        node: &node,
        unseen: query.unseen.is_some() && profile.is_some(),
    };
    let content = match &node {
        ObjectId::Root => view.home(),
        ObjectId::TvSeries(name) => view.series(name, art),
        ObjectId::TvSeason { series, season } => view.season(series, *season, &title, art),
        ObjectId::MusicArtist(name) => view.artist(name, art),
        ObjectId::MusicAlbum { artist, album } => view.album(artist, album, art),
        _ => view.listing(&title, parent.as_ref()),
    };
    let content = match content {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!("browse {oid}: {err:#}");
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    // Series and season pages describe themselves in a shared link's
    // card; other containers at least name themselves.
    let plot = match &node {
        ObjectId::TvSeries(series) => tv::series_info(&conn, series).ok().flatten().and_then(|m| m.plot),
        ObjectId::TvSeason { series, season } => tv::season_info(&conn, series, *season).ok().flatten(),
        _ => None,
    };
    let og = og_meta(
        &request_base_url(&state, &headers, https.is_some()),
        &if node == ObjectId::Root { "/".to_string() } else { format!("/browse/{oid}") },
        if matches!(node, ObjectId::TvSeries(_)) { "video.tv_show" } else { "website" },
        &title,
        plot.as_deref(),
        art,
        &state.friendly_name,
    );
    let name = heading(&node, &title);
    let page_title = if node == ObjectId::Root { &state.friendly_name } else { &name };
    let bar = ui::bar(&conn, tab_for(&conn, &node), (&node, split_year(&name).0, ""), profile.as_ref());
    drop(conn);
    let body = format!("{}<main>{}</main>", content.hero, content.main);
    let html = format!(
        "{}<body>{bar}{body}{}{}",
        ui::page_head(&xml_escape(page_title), &og),
        scripts_for(&body),
        ui::PAGE_CLOSE
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

/// The tab a container sits under.
fn tab_for(conn: &Connection, node: &ObjectId) -> Tab {
    use ObjectId::*;
    match node {
        Root => Tab::Home,
        Item(_) => Tab::None,
        Dir { root_id, .. } => match files::get_root(conn, *root_id) {
            Ok(Some(root)) => Tab::Section(root.kind),
            _ => Tab::None,
        },
        other => match other.to_id().split(':').next() {
            Some("mv") => Tab::Section(MediaKind::Movies),
            Some("tv") => Tab::Section(MediaKind::Tv),
            _ => Tab::Section(MediaKind::Music),
        },
    }
}

/// A container's name on its page: the sections go by their tabs' names,
/// the rest by the tree's.
pub fn heading(node: &ObjectId, title: &str) -> String {
    match node {
        ObjectId::Movies | ObjectId::MoviesAll => "Films".to_string(),
        ObjectId::Tv => "Series".to_string(),
        _ => title.to_string(),
    }
}

/// "Season 2 (2001)" as ("Season 2", Some("2001")).
fn split_year(title: &str) -> (&str, Option<&str>) {
    title
        .strip_suffix(')')
        .and_then(|t| t.rsplit_once(" ("))
        .filter(|(_, y)| y.len() == 4 && y.bytes().all(|b| b.is_ascii_digit()))
        .map_or((title, None), |(name, year)| (name, Some(year)))
}

fn browse_link(node: &ObjectId) -> String {
    format!("/browse/{}", node.to_id())
}

fn art_path(file_id: i64) -> String {
    format!("/art/{file_id}")
}

fn joined(parts: impl IntoIterator<Item = Option<String>>) -> String {
    parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

impl View<'_> {
    fn states<'b>(&self, items: impl Iterator<Item = &'b BrowseItem>) -> Option<States> {
        self.profile.map(|p| watch::states_for(self.state, p, items))
    }

    /// The profile's Continue watching gallery, narrowed to this page.
    fn continue_watching(&self) -> String {
        let (recent, show) = (self.state.recent_count, self.state.continue_count);
        self.profile
            .map(|p| watch::continue_html(self.state, self.conn, p, self.node, recent, show))
            .unwrap_or_default()
    }

    /// Something to watch at a glance: a recent film up top, then rows.
    /// Without a profile the picker comes first.
    fn home(&self) -> anyhow::Result<Content> {
        let recent = movies::recent(self.conn, self.state.recent_count)?;
        let mut top = movies::by_rating(self.conn, 8.0, 10.1)?;
        top.truncate(STRIP);
        let mut uhd = movies::uhd(self.conn)?;
        uhd.truncate(STRIP);
        let states = self.states(recent.iter().chain(&top).chain(&uhd));
        let films = |list: &[BrowseItem]| -> String {
            list.iter().take(STRIP).map(|f| ui::film_tile(f, states.as_ref())).collect()
        };
        let series: String = tv::series_list(self.conn)?
            .into_iter()
            .take(STRIP)
            .map(|(name, art, year)| self.series_tile(&name, art.map(art_path).as_deref(), year.map(|y| y.to_string()).as_deref()))
            .collect();
        let picker = if self.profile.is_none() { watch::home_picker_html(self.state) } else { String::new() };
        let mut main = [
            picker,
            self.continue_watching(),
            ui::strip("Recently added", Some("/browse/mv:recent"), &films(&recent)),
            ui::strip("New episodes", Some("/browse/tv:recent"), &self.new_episodes()?),
            ui::strip("Series", Some("/browse/tv"), &series),
            ui::strip("Top rated", Some("/browse/mv:rating"), &films(&top)),
            ui::strip("In 4K", Some("/browse/mv:4k"), &films(&uhd)),
        ]
        .concat();
        if main.is_empty() {
            main = "<p class=\"empty\">No films or series here yet.</p>".to_string();
        }
        Ok(Content {
            hero: format!(
                "<h1 class=\"sr\">{}</h1>{}",
                xml_escape(&self.state.friendly_name),
                self.featured(&recent, states.as_ref())
            ),
            main,
        })
    }

    /// The best rated of the newest dozen films the profile hasn't seen.
    fn featured(&self, recent: &[BrowseItem], states: Option<&States>) -> String {
        let row = |f: &BrowseItem| states.and_then(|s| s.get(&profiles::item_key(f)?));
        let pick = recent
            .iter()
            .take(12)
            .filter(|f| f.has_art && !row(f).is_some_and(|r| r.watched))
            .rev() // of equals, max_by keeps the last: the newest
            .max_by(|a, b| a.rating.unwrap_or(0.0).total_cmp(&b.rating.unwrap_or(0.0)));
        let Some(film) = pick else { return String::new() };
        let detail = files::detail(self.conn, film.file_id).ok().flatten();
        let resuming = row(film).is_some_and(|r| r.in_progress());
        Hero {
            feature: true,
            art: Some(crate::http::art_url(film)),
            kicker_html: "Recently added".to_string(),
            title: film.title.clone(),
            meta_html: [
                film.rating.map(ui::star),
                film.year.map(|y| y.to_string()),
                film.duration_ms.and_then(ui::running_time),
                film.genre.as_deref().map(xml_escape),
                is_uhd(film.width, film.height).then(|| "<span class=\"chip\">4K</span>".to_string()),
            ]
            .into_iter()
            .flatten()
            .collect(),
            plot: detail.and_then(|d| d.plot),
            acts_html: format!(
                "<a class=\"btn go\" href=\"/play/{0}\">▶ {1}</a><a class=\"btn\" href=\"/item/{0}\">More</a>",
                film.file_id,
                if resuming { "Resume" } else { "Play" }
            ),
        }
        .html()
    }

    /// The latest episodes, a tile per series: one links to itself,
    /// several to the series.
    fn new_episodes(&self) -> anyhow::Result<String> {
        let mut groups: Vec<(String, Vec<BrowseItem>)> = Vec::new();
        for ep in tv::recent(self.conn, self.state.recent_count)? {
            let Some(series) = ep.series.clone() else { continue };
            match groups.iter_mut().find(|(name, _)| name.eq_ignore_ascii_case(&series)) {
                Some((_, eps)) => eps.push(ep),
                None => groups.push((series, vec![ep])),
            }
        }
        Ok(groups
            .iter()
            .map(|(series, eps)| {
                let art = eps.iter().find(|e| e.has_art).map(|e| art_path(e.art_file_id.unwrap_or(e.file_id)));
                let (href, sub) = match eps.as_slice() {
                    [one] => (format!("/item/{}", one.file_id), episode_code(one)),
                    many => {
                        let href = browse_link(&ObjectId::TvSeries(series.clone()));
                        (href, ui::count(many.len(), "new episode"))
                    }
                };
                ui::folder_tile(&href, art.as_deref(), series, &sub)
            })
            .collect())
    }

    fn series_tile(&self, name: &str, art: Option<&str>, year: Option<&str>) -> String {
        let rating = tv::series_info(self.conn, name).ok().flatten().and_then(|m| m.rating);
        ui::folder_tile(
            &browse_link(&ObjectId::TvSeries(name.to_string())),
            art,
            name,
            &joined([year.map(str::to_string), rating.map(|r| format!("★ {r:.1}"))]),
        )
    }

    /// The Play button for a run of episodes, and where it picks up.
    fn play_button(&self, episodes: &[BrowseItem]) -> String {
        let Some((episode, row)) = watch::pick_up(self.state, self.profile, episodes) else {
            return String::new();
        };
        let verb = if row.is_some() { "Resume" } else { "Play" };
        let note = match &row {
            Some(_) => format!("<span class=\"marks\" data-watch>{}</span>", watch::note_html(row.as_ref(), episode.file_id)),
            None => String::new(),
        };
        format!("<a class=\"btn go\" href=\"/play/{}\">▶ {verb} {}</a>{note}", episode.file_id, episode_code(&episode))
    }

    fn series(&self, name: &str, art: Option<i64>) -> anyhow::Result<Content> {
        let meta = tv::series_info(self.conn, name)?;
        let episodes = tv::series_episodes(self.conn, name)?;
        let seasons = tree::browse_children(self.conn, self.node, self.state.recent_count)?;
        let states = self.states(episodes.iter());
        let imdb = meta.as_ref().and_then(|m| m.imdb_id.as_deref()).and_then(imdb_title_id);
        let hero = Hero {
            art: art.map(|id| format!("/art/{id}")),
            title: name.to_string(),
            meta_html: [
                meta.as_ref().and_then(|m| m.rating).map(ui::star),
                meta.as_ref().and_then(|m| m.premiered.as_deref()).map(|d| format!("Premiered {}", xml_escape(&long_date(d)))),
                Some(ui::count(seasons.len(), "season")),
                Some(ui::count(episodes.len(), "episode")),
            ]
            .into_iter()
            .flatten()
            .collect(),
            plot: meta.as_ref().and_then(|m| m.plot.clone()),
            acts_html: format!("{}{}", self.play_button(&episodes), imdb.map(imdb_button).unwrap_or_default()),
            ..Hero::default()
        };
        let tiles = self.folders(&seasons, &|child| counts::for_children(self.state, self.conn, self.node).get(&counts::canon(child)).copied());
        Ok(Content {
            hero: hero.html(),
            main: format!(
                "<section><div class=\"head\"><h2>Seasons</h2></div>{tiles}</section>{}",
                episode_grid_html(&episodes, states.as_ref())
            ),
        })
    }

    fn season(&self, series: &str, season: i64, title: &str, art: Option<i64>) -> anyhow::Result<Content> {
        let episodes = tv::episodes(self.conn, series, season)?;
        let (name, year) = split_year(title);
        let hero = Hero {
            art: art.map(|id| format!("/art/{id}")),
            kicker_html: format!(
                "<a href=\"{}\">{}</a>",
                browse_link(&ObjectId::TvSeries(series.to_string())),
                xml_escape(series)
            ),
            title: name.to_string(),
            meta_html: [year.map(str::to_string), Some(ui::count(episodes.len(), "episode"))].into_iter().flatten().collect(),
            plot: tv::season_info(self.conn, series, season)?,
            acts_html: self.play_button(&episodes),
            ..Hero::default()
        };
        Ok(Content { hero: hero.html(), main: self.rows_of(self.node)? })
    }

    fn artist(&self, name: &str, art: Option<i64>) -> anyhow::Result<Content> {
        let albums = tree::browse_children(self.conn, self.node, self.state.recent_count)?;
        let hero = Hero {
            art: art.map(|id| format!("/art/{id}")),
            title: name.to_string(),
            meta_html: vec![ui::count(albums.len(), "album")],
            ..Hero::default()
        };
        let songs = counts::for_children(self.state, self.conn, self.node);
        let main = self.folders(&albums, &|child| songs.get(&counts::canon(child)).copied());
        Ok(Content { hero: hero.html(), main })
    }

    fn album(&self, artist: &str, album: &str, art: Option<i64>) -> anyhow::Result<Content> {
        let tracks = media_db::queries::music::tracks_for_album(self.conn, artist, album)?;
        let length: i64 = tracks.iter().filter_map(|t| t.duration_ms).sum();
        let hero = Hero {
            art: art.map(|id| format!("/art/{id}")),
            kicker_html: format!(
                "<a href=\"{}\">{}</a>",
                browse_link(&ObjectId::MusicArtist(artist.to_string())),
                xml_escape(artist)
            ),
            title: album.to_string(),
            meta_html: [
                tracks.iter().find_map(|t| t.year).map(|y| y.to_string()),
                Some(ui::count(tracks.len(), "song")),
                ui::running_time(length),
            ]
            .into_iter()
            .flatten()
            .collect(),
            // A song's own page is its player.
            acts_html: tracks
                .first()
                .map(|t| format!("<a class=\"btn go\" href=\"/item/{}\">▶ Play</a>", t.file_id))
                .unwrap_or_default(),
            ..Hero::default()
        };
        Ok(Content { hero: hero.html(), main: self.rows_of(self.node)? })
    }

    /// A container's items as rows.
    fn rows_of(&self, node: &ObjectId) -> anyhow::Result<String> {
        let items = items_of(tree::browse_children(self.conn, node, self.state.recent_count)?);
        let states = self.states(items.iter());
        Ok(rows_html(&items, states.as_ref()))
    }

    /// Every other container: filters or the way back, a heading, then
    /// films as a wall of posters, pictured folders likewise, plain
    /// folders as an index and anything else as rows.
    fn listing(&self, title: &str, parent: Option<&ObjectId>) -> anyhow::Result<Content> {
        // The two sections whose first view is everything in them.
        let shown = match self.node {
            ObjectId::Movies => &ObjectId::MoviesAll,
            ObjectId::Music => &ObjectId::MusicAlbums,
            other => other,
        };
        let (mut folders, mut items) = (Vec::new(), Vec::new());
        let mut children = tree::browse_children(self.conn, shown, self.state.recent_count)?;
        // The views of files as they are on disk stay plain lists.
        if !matches!(shown, ObjectId::Dir { .. } | ObjectId::MoviesFolders | ObjectId::MusicFolders | ObjectId::TvFolders) {
            folders::decorate(self.state, self.conn, shown, &mut children);
        }
        for entry in children {
            match entry {
                tree::Entry::Item { item, .. } => items.push(item),
                // The section's other views, which the pills carry.
                tree::Entry::Container { ref id, .. } if *shown == ObjectId::Tv && !id.starts_with("tv:ser:") => {}
                folder => folders.push(folder),
            }
        }
        let states = self.states(items.iter());
        let seen = |i: &BrowseItem| {
            profiles::item_key(i).and_then(|k| states.as_ref()?.get(&k)).is_some_and(|r| r.watched)
        };
        // Folder views show files as they are on disk, a line each.
        let wall = !items.is_empty()
            && !matches!(shown, ObjectId::Dir { .. })
            && items.iter().all(|i| i.kind == MediaKind::Movies);
        if self.unseen {
            items.retain(|i| !seen(i));
        }
        let leaves = counts::for_children(self.state, self.conn, shown);
        let folders_html = self.folders(&folders, &|child| leaves.get(&counts::canon(child)).copied());
        let items_html = if wall {
            let tiles: String = items.iter().map(|i| ui::film_tile(i, states.as_ref())).collect();
            if tiles.is_empty() { tiles } else { format!("<div class=\"wall\">{tiles}</div>") }
        } else {
            rows_html(&items, states.as_ref())
        };
        let nothing = match (folders.is_empty() && items.is_empty(), self.unseen) {
            (true, true) => "<p class=\"empty\">You have seen everything here.</p>",
            (true, false) => "<p class=\"empty\">Nothing here yet.</p>",
            _ => "",
        };
        let n = match (folders.len(), items.len()) {
            (_, n) if wall => ui::count(n, "film"),
            (0, 0) => String::new(),
            (0, n) if items.iter().all(|i| i.kind == MediaKind::Tv) => ui::count(n, "episode"),
            (0, n) if items.iter().all(|i| i.kind == MediaKind::Music) => ui::count(n, "song"),
            (0, n) => ui::count(n, "file"),
            (n, _) => n.to_string(),
        };
        let (filters, by) = self.filters()?;
        let back = match parent.filter(|_| filters.is_empty()) {
            Some(parent) => {
                let name = match tree::browse_metadata(self.conn, parent)? {
                    tree::Entry::Container { title, .. } => heading(parent, &title),
                    tree::Entry::Item { item, .. } => item.title,
                };
                format!("<p class=\"crumb\"><a href=\"{}\">← {}</a></p>", browse_link(parent), xml_escape(&name))
            }
            None => String::new(),
        };
        Ok(Content {
            hero: String::new(),
            main: format!(
                "{filters}{back}<div class=\"listing\"><h1>{}</h1><span class=\"n\">{n}</span>{by}</div>{}{nothing}{folders_html}{items_html}",
                xml_escape(&heading(self.node, title)),
                self.continue_watching(),
            ),
        })
    }

    /// A section's pills, and its less used ways in beside the heading.
    /// Empty on pages the pills don't name, which link back instead.
    fn filters(&self) -> anyhow::Result<(String, String)> {
        use ObjectId::*;
        let section = match self.node {
            Movies | MoviesAll | MoviesRecent | MoviesUhd | MoviesGenre(_) => Movies,
            Tv | TvRecent | TvUhd => Tv,
            Music | MusicAlbums | MusicRecent | MusicArtists | MusicByGenre => Music,
            _ => return Ok(Default::default()),
        };
        let mut views: Vec<(ObjectId, String)> = match section {
            Movies => vec![(Movies, "All".into()), (MoviesRecent, "Recently added".into()), (MoviesUhd, "4K".into())],
            Tv => vec![(Tv, "All".into()), (TvRecent, "Recently added".into()), (TvUhd, "4K".into())],
            _ => vec![
                (Music, "Albums".into()),
                (MusicRecent, "Recently added".into()),
                (MusicArtists, "Artists".into()),
                (MusicByGenre, "Genres".into()),
            ],
        };
        let leaves = counts::for_children(self.state, self.conn, &section);
        views.retain(|(node, _)| leaves.get(&counts::canon(node)) != Some(&0));
        let keep = if self.unseen { "?unseen=1" } else { "" };
        let here = match self.node {
            MoviesAll => &Movies,
            MusicAlbums => &Music,
            other => other,
        };
        let pill = |(node, label): (ObjectId, String)| (format!("{}{keep}", browse_link(&node)), label, node == *here);
        let mut pills: Vec<(String, String, bool)> = views.into_iter().map(pill).collect();
        let mut ways = vec![];
        if section == Movies {
            if self.profile.is_some() {
                let link = browse_link(self.node);
                let toggled = if self.unseen { link } else { format!("{link}?unseen=1") };
                pills.push((toggled, "Not seen".to_string(), self.unseen));
            }
            pills.extend(movies::genres(self.conn)?.into_iter().map(|(id, name)| pill((MoviesGenre(id), name))));
            ways.extend([
                (MoviesByYear, "Year"),
                (MoviesByDecade, "Decade"),
                (MoviesByDirector, "Director"),
                (MoviesByFranchise, "Franchise"),
                (MoviesByRating, "Rating"),
            ]);
        }
        ways.push((
            match section {
                Movies => MoviesFolders,
                Tv => TvFolders,
                _ => MusicFolders,
            },
            "Folders",
        ));
        let ways: String = ways
            .iter()
            .map(|(node, name)| format!("<a href=\"{}\">{name}</a>", browse_link(node)))
            .collect();
        let by = format!("<nav class=\"by\" aria-label=\"Browse by\"><span>Browse by</span>{ways}</nav>");
        Ok((ui::pills(&pills), by))
    }

    /// Folders: as posters when any of them has a picture, else as an
    /// index of names with how much is under each.
    fn folders(&self, entries: &[tree::Entry], leaves: &dyn Fn(&ObjectId) -> Option<i64>) -> String {
        let mut list = Vec::new();
        for entry in entries {
            if let tree::Entry::Container { id, title, .. } = entry {
                if let Some(node) = ObjectId::parse(id) {
                    list.push((node, title.as_str(), entry.picture()));
                }
            }
        }
        let pictured = list.iter().any(|(_, _, art)| art.is_some())
            || matches!(list.first(), Some((ObjectId::TvSeries(_) | ObjectId::MusicAlbum { .. }, _, _)));
        if list.is_empty() {
            return String::new();
        }
        if !pictured {
            let links: String = list
                .iter()
                .map(|(node, title, _)| {
                    let n = leaves(node).map(|n| format!("<span class=\"n\">{n}</span>")).unwrap_or_default();
                    format!("<li><a href=\"{}\"><span>{}</span>{n}</a></li>", browse_link(node), xml_escape(title))
                })
                .collect();
            return format!("<ul class=\"index\">{links}</ul>");
        }
        let square = matches!(
            list.first(),
            Some((ObjectId::MusicAlbum { .. } | ObjectId::MusicArtist(_) | ObjectId::MusicGenre(_), _, _))
        );
        let tiles: String = list
            .iter()
            .map(|(node, title, art)| {
                let art = art.as_deref();
                let (name, year) = split_year(title);
                let n = |noun: &str| leaves(node).map(|n| ui::count(n as usize, noun));
                match node {
                    ObjectId::TvSeries(series) => self.series_tile(series, art, year),
                    ObjectId::TvSeason { .. } => {
                        ui::folder_tile(&browse_link(node), art, name, &joined([year.map(str::to_string), n("episode")]))
                    }
                    // Among all albums the artist says more than a count.
                    ObjectId::MusicAlbum { artist, .. } if !matches!(self.node, ObjectId::MusicArtist(_)) => {
                        ui::folder_tile(&browse_link(node), art, title, artist)
                    }
                    ObjectId::MusicAlbum { .. } | ObjectId::MusicArtist(_) | ObjectId::MusicGenre(_) => {
                        ui::folder_tile(&browse_link(node), art, title, &n("song").unwrap_or_default())
                    }
                    _ => ui::folder_tile(&browse_link(node), art, title, &n("film").unwrap_or_default()),
                }
            })
            .collect();
        format!("<div class=\"wall{}\">{tiles}</div>", if square { " square" } else { "" })
    }
}

fn items_of(entries: Vec<tree::Entry>) -> Vec<BrowseItem> {
    entries
        .into_iter()
        .filter_map(|e| match e {
            tree::Entry::Item { item, .. } => Some(item),
            _ => None,
        })
        .collect()
}

/// "S02E03", or the title of an unnumbered episode.
fn episode_code(ep: &BrowseItem) -> String {
    match (ep.season, ep.episode) {
        (Some(s), Some(e)) => format!("S{s:02}E{e:02}"),
        _ => xml_escape(&ep.title),
    }
}

/// A banner's link to IMDb, for a validated id.
pub fn imdb_button(id: &str) -> String {
    format!("<a class=\"btn\" href=\"https://www.imdb.com/title/{id}/\">IMDb</a>")
}

/// Items as rows; nothing without any.
pub fn rows_html(items: &[BrowseItem], states: Option<&States>) -> String {
    if items.is_empty() {
        return String::new();
    }
    let rows: String = items.iter().map(|i| listing_row(i, states)).collect();
    format!("<ul class=\"rows\">{rows}</ul>")
}

/// One row: with a profile the seen tick, the title, then where it was
/// left, the running time, 4K and the IMDb rating at the right. The
/// row opens the item's details card on hover or focus (CARDS_SCRIPT
/// fills it from /card/{id}).
fn listing_row(item: &BrowseItem, states: Option<&States>) -> String {
    let (tick, note) = watch::row_marks(item, states);
    let length = item.duration_ms.and_then(|ms| match item.kind {
        MediaKind::Music => Some(watch::clock(ms)),
        _ => ui::running_time(ms),
    });
    let uhd = item.kind != MediaKind::Music && is_uhd(item.width, item.height);
    format!(
        "<li class=\"row\" data-card=\"{0}\" data-watch>{tick}<a href=\"/item/{0}\">{1}</a>\
         <span class=\"rt\">{note}{2}{3}{4}</span><span class=\"card\"></span></li>",
        item.file_id,
        xml_escape(&item.title),
        if uhd { "<span class=\"uhd\">4K</span>" } else { "" },
        length.map(|l| format!("<span>{l}</span>")).unwrap_or_default(),
        rating_chip(item.rating)
    )
}

/// (background, text) for a rating: green from 7.5, yellow from 5.5, red
/// below — white text on green/red, dark on yellow.
fn rating_colours(rating: f64) -> (&'static str, &'static str) {
    if rating >= 7.5 {
        ("#2e7d32", "#fff")
    } else if rating >= 5.5 {
        ("#fbc02d", "#222")
    } else {
        ("#c62828", "#fff")
    }
}

/// The IMDb rating as a small coloured box at the right edge of a row.
/// Empty when the item has no rating.
fn rating_chip(rating: Option<f64>) -> String {
    let Some(rating) = rating else {
        return String::new();
    };
    let (background, colour) = rating_colours(rating);
    format!("<span class=\"rate\" title=\"IMDb rating\" style=\"color:{colour};background:{background}\">{rating:.1}</span>")
}

/// Season × episode grid of rating boxes for a series page: seasons down,
/// episode numbers across, each box linking to the episode's page. Grey
/// "–" for episodes without a rating; blank where a number is missing.
/// A seen episode is ringed, one left part-way dashed. Empty when nothing
/// is numbered.
fn episode_grid_html(episodes: &[BrowseItem], states: Option<&States>) -> String {
    let numbered: Vec<&BrowseItem> = episodes
        .iter()
        .filter(|e| e.season.is_some() && e.episode.is_some_and(|n| n > 0))
        .collect();
    let Some(max_episode) = numbered.iter().filter_map(|e| e.episode).max() else {
        return String::new();
    };
    let mut seasons: Vec<i64> = numbered.iter().filter_map(|e| e.season).collect();
    seasons.sort_unstable();
    seasons.dedup();

    let mut html = String::from(
        "<section><div class=\"head\"><h2>Episode ratings</h2></div>\
         <div class=\"scroll\"><table class=\"grid\"><tr><th></th>",
    );
    for n in 1..=max_episode {
        html.push_str(&format!("<th>{n}</th>"));
    }
    html.push_str("</tr>");
    for season in seasons {
        html.push_str(&format!("<tr><th>S{season}</th>"));
        for n in 1..=max_episode {
            let cell = numbered
                .iter()
                .find(|e| e.season == Some(season) && e.episode == Some(n));
            match cell {
                Some(e) => {
                    let (class, style, text) = match e.rating {
                        Some(r) => {
                            let (bg, fg) = rating_colours(r);
                            ("", format!(" style=\"color:{fg};background:{bg}\""), format!("{r:.1}"))
                        }
                        None => ("none", String::new(), "–".to_string()),
                    };
                    let row = states.and_then(|s| profiles::item_key(e).and_then(|k| s.get(&k)));
                    let (ring, mark) = match row {
                        Some(r) if r.watched => ("seen", " · seen"),
                        Some(r) if r.in_progress() => ("part", " · part-way"),
                        _ => ("", ""),
                    };
                    html.push_str(&format!(
                        "<td><a href=\"/item/{}\" title=\"S{season:02}E{n:02} · {}{mark}\" class=\"{class} {ring}\"{style}>{text}</a></td>",
                        e.file_id,
                        xml_escape(&e.title)
                    ));
                }
                None => html.push_str("<td></td>"),
            }
        }
        html.push_str("</tr>");
    }
    html.push_str("</table></div></section>");
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_year_splits_off_only_when_it_is_one() {
        assert_eq!(split_year("Season 2 (2001)"), ("Season 2", Some("2001")));
        assert_eq!(split_year("Specials"), ("Specials", None));
        assert_eq!(split_year("Show (US)"), ("Show (US)", None));
        assert_eq!(split_year("(2001)"), ("(2001)", None));
    }

    #[test]
    fn rows_escape_titles() {
        let item = BrowseItem::new(3, MediaKind::Tv, "<script>\"".into(), "video/mp4".into(), 1);
        let html = rows_html(&[item], None);
        assert!(!html.contains("<script>"), "{html}");
        assert_eq!(rows_html(&[], None), "");
    }
}
