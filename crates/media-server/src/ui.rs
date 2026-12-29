//! What the web pages are built from: the head with its one stylesheet
//! (ui.css), the bar across the top, the banner, and the poster tiles
//! and pills the listings are made of. Text arrives escaped where a
//! parameter says html, and is escaped here everywhere else.

use media_db::queries::files;
use media_db::{BrowseItem, MediaKind};
use rusqlite::Connection;

use crate::didl::xml_escape;
use crate::objectid::ObjectId;
use crate::profiles::{self, Profile};
use crate::watch::{self, States};

const STYLE: &str = include_str!("ui.css");

pub const PAGE_CLOSE: &str = "\n</body></html>\n";

/// Everything before <body>: doctype, <html>/<head>, charset, viewport,
/// the title, the device icon as favicon / home-screen icon (the same
/// PNGs device.xml advertises), the stylesheet and any page-specific
/// head markup. Every page ends with PAGE_CLOSE.
pub fn page_head(title: &str, extra: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title}</title>\
         <link rel=\"icon\" type=\"image/png\" sizes=\"48x48\" href=\"/icon/48.png\">\
         <link rel=\"icon\" type=\"image/png\" sizes=\"120x120\" href=\"/icon/120.png\">\
         <link rel=\"apple-touch-icon\" href=\"/icon/120.png\"><style>\n{STYLE}</style>{extra}</head>\n"
    )
}

/// Where a page sits in the bar: which tab is lit.
#[derive(Clone, Copy, PartialEq)]
pub enum Tab {
    Home,
    Section(MediaKind),
    None,
}

/// The bar across the top of every page but the player: a tab per kind
/// of library there is, the search box, and who is watching. `search`
/// is the container the box searches, its name for the placeholder, and
/// the words already in it; the top of the tree is "everything".
pub fn bar(conn: &Connection, tab: Tab, search: (&ObjectId, &str, &str), profile: Option<&Profile>) -> String {
    let roots = files::list_roots(conn).unwrap_or_default();
    let mut tabs = vec![(Tab::Home, "/".to_string(), "Home")];
    for (kind, node, name) in [
        (MediaKind::Movies, ObjectId::Movies, "Films"),
        (MediaKind::Tv, ObjectId::Tv, "Series"),
        (MediaKind::Music, ObjectId::Music, "Music"),
    ] {
        if roots.iter().any(|r| r.kind == kind) {
            tabs.push((Tab::Section(kind), format!("/browse/{}", node.to_id()), name));
        }
    }
    let tabs: String = tabs
        .iter()
        .map(|(t, href, name)| {
            let on = if *t == tab { " class=\"on\" aria-current=\"true\"" } else { "" };
            format!("<a href=\"{href}\"{on}>{name}</a>")
        })
        .collect();
    let (scope, scope_name, words) = search;
    let hint = if *scope == ObjectId::Root {
        "Search everything".to_string()
    } else {
        format!("Search in {}", xml_escape(scope_name))
    };
    format!(
        "<header class=\"bar\"><nav aria-label=\"Sections\">{tabs}</nav>\
         <form action=\"/search\" role=\"search\"><input type=\"hidden\" name=\"in\" value=\"{}\">\
         <input type=\"search\" name=\"mq\" value=\"{}\" autocomplete=\"off\" placeholder=\"{hint}\" aria-label=\"{hint}\"></form>\
         {}</header>",
        xml_escape(&scope.to_id()),
        xml_escape(words),
        watch::chip_html(profile)
    )
}

/// The banner: a poster over a blurred wash of itself, the title, and
/// what to do with it. Fields ending in _html are markup.
#[derive(Default)]
pub struct Hero {
    /// The home page's pick rather than a page's own subject.
    pub feature: bool,
    pub art: Option<String>,
    pub kicker_html: String,
    pub title: String,
    pub meta_html: Vec<String>,
    pub plot: Option<String>,
    pub acts_html: String,
}

impl Hero {
    pub fn html(&self) -> String {
        let art = self
            .art
            .as_deref()
            .map(|src| {
                format!(
                    "<img class=\"wash\" src=\"{src}\" alt=\"\" aria-hidden=\"true\">\
                     <img class=\"poster\" src=\"{src}\" alt=\"\">"
                )
            })
            .unwrap_or_default();
        let part = |open: &str, body: &str, close: &str| {
            if body.is_empty() { String::new() } else { format!("{open}{body}{close}") }
        };
        // The home page's pick is one item among several, so its title
        // is not the page's heading.
        let level = if self.feature { "h2" } else { "h1" };
        let meta: String = self.meta_html.iter().map(|m| format!("<span>{m}</span>")).collect();
        let plot = self.plot.as_deref().map(str::trim).map(xml_escape).unwrap_or_default();
        format!(
            "<div class=\"hero{}\">{art}<div class=\"words\">{}<{level} class=\"big\">{}</{level}>{}{}{}</div></div>",
            if self.feature { " feature" } else { "" },
            part("<p class=\"kicker\">", &self.kicker_html, "</p>"),
            xml_escape(&self.title),
            part("<p class=\"meta\">", &meta, "</p>"),
            part("<p class=\"plot\">", &plot, "</p>"),
            part("<div class=\"acts\">", &self.acts_html, "</div>"),
        )
    }
}

/// "★ 8.4", for a banner's facts.
pub fn star(rating: f64) -> String {
    format!("<span class=\"star\" title=\"IMDb rating\">★ {rating:.1}</span>")
}

/// "1 h 55 min", "24 min"; under a minute, nothing worth saying.
pub fn running_time(ms: i64) -> Option<String> {
    let minutes = (ms + 30_000) / 60_000;
    match (minutes / 60, minutes % 60) {
        (0, 0) => None,
        (0, m) => Some(format!("{m} min")),
        (h, 0) => Some(format!("{h} h")),
        (h, m) => Some(format!("{h} h {m} min")),
    }
}

/// A poster (or, without one, its name in the space) for a tile.
fn art_html(src: Option<&str>, name: &str, over_html: &str) -> String {
    match src {
        Some(src) => format!(
            "<span class=\"art\"><img src=\"{src}\" alt=\"\" loading=\"lazy\">{over_html}</span>"
        ),
        None => format!("<span class=\"art\" data-name=\"{}\">{over_html}</span>", xml_escape(name)),
    }
}

/// How far in a program was left, as a bar along its poster's foot.
fn progress_html(row: Option<&profiles::WatchRow>) -> String {
    row.filter(|r| r.in_progress())
        .and_then(|r| Some((r.position_ms, r.duration_ms.filter(|d| *d > 0)?)))
        .map(|(at, of)| {
            format!("<span class=\"bar-seen\"><i style=\"width:{}%\"></i></span>", (at * 100 / of).clamp(2, 100))
        })
        .unwrap_or_default()
}

/// A film's bare name: the tree puts the year (and, in a rating bucket,
/// the score) into its title for clients that show nothing else.
fn film_name(item: &BrowseItem) -> &str {
    let mut name = item.title.as_str();
    if let Some(rating) = item.rating {
        name = name.strip_prefix(&format!("{rating:.1} · ")).unwrap_or(name);
    }
    if let Some(year) = item.year {
        name = name.strip_suffix(&format!(" ({year})")).unwrap_or(name);
    }
    name
}

/// A film: poster, name, year and rating; with a profile, its seen tick
/// and where it was left. The details card opens beside it on hover.
pub fn film_tile(item: &BrowseItem, states: Option<&States>) -> String {
    let name = film_name(item);
    let art = item.has_art.then(|| crate::http::art_url(item));
    let row = states.and_then(|s| s.get(&profiles::item_key(item)?));
    let (tick, note) = watch::row_marks(item, states);
    let sub: Vec<String> = [item.year.map(|y| y.to_string()), item.rating.map(|r| format!("★ {r:.1}"))]
        .into_iter()
        .flatten()
        .collect();
    format!(
        "<div class=\"tile\" data-card=\"{id}\" data-watch><a href=\"/item/{id}\">{}\
         <span class=\"name\">{}</span></a>{}{tick}<span class=\"sub\">{}</span>{note}<span class=\"card\"></span></div>",
        art_html(art.as_deref(), name, &progress_html(row)),
        xml_escape(name),
        if crate::http::is_uhd(item.width, item.height) { "<span class=\"uhd\">4K</span>" } else { "" },
        sub.join(" · "),
        id = item.file_id,
    )
}

/// A container worth a picture: a series, a season, a franchise, an album.
pub fn folder_tile(href: &str, art_id: Option<i64>, name: &str, sub: &str) -> String {
    let art = art_id.map(|id| format!("/art/{id}"));
    let name_html = xml_escape(name);
    format!(
        "<div class=\"tile\"><a href=\"{href}\" title=\"{name_html}\">{}<span class=\"name\">{name_html}</span></a>\
         <span class=\"sub\">{}</span></div>",
        art_html(art.as_deref(), name, ""),
        xml_escape(sub)
    )
}

/// An entry of the Continue watching gallery: straight into the player,
/// with a × to take it off the list.
pub fn continue_tile(item: &BrowseItem, name: &str, standing: &str, row: Option<&profiles::WatchRow>) -> String {
    let art = item.has_art.then(|| crate::http::art_url(item));
    let title = item.series.as_deref().filter(|_| item.kind == MediaKind::Tv).unwrap_or(&item.title);
    let name = xml_escape(name);
    format!(
        "<div class=\"tile\" data-card=\"{id}\" data-dismiss=\"{id}\" data-name=\"{name}\"><a href=\"/play/{id}\">{}\
         <span class=\"name\">{}</span></a><button type=\"button\" class=\"dismiss\" title=\"Remove from Continue watching\" \
         aria-label=\"Remove {name} from Continue watching\">×</button><span class=\"sub\">{}</span><span class=\"card\"></span></div>",
        art_html(art.as_deref(), title, &progress_html(row)),
        xml_escape(title),
        xml_escape(standing),
        id = item.file_id,
    )
}

/// A titled row of tiles that scrolls sideways; nothing without tiles.
pub fn strip(title: &str, more: Option<&str>, tiles: &str) -> String {
    if tiles.is_empty() {
        return String::new();
    }
    let more = more.map(|href| format!("<a href=\"{href}\">See all</a>")).unwrap_or_default();
    format!(
        "<section><div class=\"head\"><h2>{}</h2>{more}</div><div class=\"strip\">{tiles}</div></section>",
        xml_escape(title)
    )
}

/// A row of pills: (link, label, whether it is the one being shown).
pub fn pills(list: &[(String, String, bool)]) -> String {
    let links: String = list
        .iter()
        .map(|(href, label, on)| {
            format!(
                "<a href=\"{href}\"{}>{}</a>",
                if *on { " class=\"on\" aria-current=\"true\"" } else { "" },
                xml_escape(label)
            )
        })
        .collect();
    format!("<nav class=\"pills\" aria-label=\"Filters\">{links}</nav>")
}

/// "1 film", "205 films".
pub fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn film(title: &str, year: Option<i64>, rating: Option<f64>) -> BrowseItem {
        let mut f = BrowseItem::new(7, MediaKind::Movies, title.into(), "video/mp4".into(), 1);
        f.year = year;
        f.rating = rating;
        f
    }

    #[test]
    fn a_film_tile_sheds_what_the_tree_put_in_the_title() {
        assert_eq!(film_name(&film("8.0 · Heat (1995)", Some(1995), Some(8.0))), "Heat");
        assert_eq!(film_name(&film("Heat (1995)", Some(1995), None)), "Heat");
        // Only its own year goes: a title may end in another.
        assert_eq!(film_name(&film("Blade Runner (2049)", Some(2017), None)), "Blade Runner (2049)");
    }

    #[test]
    fn tiles_escape_names_everywhere() {
        let html = film_tile(&film("\"><script>", None, None), None);
        assert!(!html.contains("<script>"), "{html}");
        assert!(!html.contains("\"\">"), "{html}");
        let html = folder_tile("/browse/tv", None, "<b>\"", "<i>");
        assert!(!html.contains("<b>") && !html.contains("<i>"), "{html}");
    }

    #[test]
    fn running_times_read_as_people_say_them() {
        assert_eq!(running_time(6_906_000).as_deref(), Some("1 h 55 min"));
        assert_eq!(running_time(7_200_000).as_deref(), Some("2 h"));
        assert_eq!(running_time(1_440_000).as_deref(), Some("24 min"));
        assert_eq!(running_time(5_000), None);
    }
}
