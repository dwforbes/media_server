use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, get, post};
use axum::Router;
use media_db::mime::{AUDIO_EXTENSIONS, VIDEO_EXTENSIONS};
use media_db::queries::{self, files, music, tv};
use media_db::sidecar;
use rusqlite::Connection;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::didl::{self, xml_escape, DLNA_FEATURES};
use crate::browse::{self, browse_page, BrowseQuery};
use crate::objectid::ObjectId;
use crate::profiles;
use crate::ui::{self, page_head, PAGE_CLOSE};
use crate::{folders, soap, tree, xml};

/// Truncate on a word boundary with an ellipsis. Long synopses are cut
/// down for the player's hover card and for link-preview descriptions.
fn truncate_words(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    let cut = cut.rsplit_once(' ').map(|(head, _)| head.to_string()).unwrap_or(cut);
    format!("{cut}…")
}

/// Open Graph tags (plus a Twitter card hint) for the page head, so a
/// link shared into a chat or feed unfurls into a title / description /
/// poster card. Scrapers resolve no relative URLs, so everything is
/// absolute against the origin the visitor actually used; the image is
/// the downscaled /art/{id}/og.jpg rendition because several platforms
/// silently drop preview images beyond a few hundred KB.
pub(crate) fn og_meta(
    base: &str,
    path: &str,
    kind: &str,
    title: &str,
    description: Option<&str>,
    art_id: Option<i64>,
    site: &str,
) -> String {
    let mut out = format!(
        "<meta property=\"og:type\" content=\"{kind}\">\
         <meta property=\"og:site_name\" content=\"{}\">\
         <meta property=\"og:url\" content=\"{}{}\">\
         <meta property=\"og:title\" content=\"{}\">\
         <meta name=\"twitter:card\" content=\"summary\">",
        xml_escape(site),
        xml_escape(base),
        xml_escape(path),
        xml_escape(title)
    );
    if let Some(desc) = description.map(str::trim).filter(|d| !d.is_empty()) {
        out.push_str(&format!(
            "<meta property=\"og:description\" content=\"{}\">",
            xml_escape(&truncate_words(desc, 300))
        ));
    }
    if let Some(id) = art_id {
        out.push_str(&format!(
            "<meta property=\"og:image\" content=\"{}/art/{id}/og.jpg\">",
            xml_escape(base)
        ));
    }
    out
}

/// The browser-tab <title> for one playable item. Episodes carry their
/// season and series — "Do Not Resuscitate (S02 - The Sopranos)" — so a
/// tab stays identifiable among others; everything else is the title
/// with its year.
fn tab_title(detail: &files::ItemDetail) -> String {
    match (&detail.series, detail.season) {
        (Some(series), Some(season)) => {
            format!("{} (S{season:02} - {series})", detail.title)
        }
        _ => match detail.year {
            Some(year) => format!("{} ({year})", detail.title),
            None => detail.title.clone(),
        },
    }
}

/// OG tags for one playable item, shared by the detail and player pages.
/// The plain-text title carries the context a bare episode or track title
/// lacks when it lands in a chat: series and SxxEyy for TV, the artist
/// for music, the year for movies.
fn item_og_meta(base: &str, path: &str, detail: &files::ItemDetail, site: &str) -> String {
    let title = match (&detail.series, detail.season, detail.episode) {
        (Some(series), Some(season), Some(episode)) => {
            format!("{series} S{season:02}E{episode:02} — {}", detail.title)
        }
        _ => match (detail.kind, detail.artist.as_deref()) {
            (media_db::MediaKind::Music, Some(artist)) => {
                format!("{artist} — {}", detail.title)
            }
            _ => match detail.year {
                Some(year) => format!("{} ({year})", detail.title),
                None => detail.title.clone(),
            },
        },
    };
    let description = detail
        .plot
        .clone()
        .filter(|p| !p.trim().is_empty())
        .or_else(|| {
            // Tracks have no synopsis; the album is the next best context.
            (detail.kind == media_db::MediaKind::Music)
                .then(|| detail.album.clone())
                .flatten()
        });
    let kind = match detail.kind {
        media_db::MediaKind::Movies => "video.movie",
        media_db::MediaKind::Tv => "video.episode",
        media_db::MediaKind::Music => "music.song",
    };
    og_meta(
        base,
        path,
        kind,
        &title,
        description.as_deref(),
        detail.has_art.then_some(detail.file_id),
        site,
    )
}

const CDS_SERVICE: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
const CMS_SERVICE: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";

/// ConnectionManager's SourceProtocolInfo: one generic http-get entry
/// per MIME type served. Answers GetProtocolInfo and the initial event.
pub fn source_protocol_info() -> String {
    VIDEO_EXTENSIONS
        .iter()
        .chain(AUDIO_EXTENSIONS)
        .map(|(_, mime)| format!("http-get:*:{mime}:*"))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(",")
}

pub struct AppState {
    /// Viewer profiles and watch state — the server's own database
    /// (see profiles.rs); the catalog stays read-only.
    pub profiles: std::sync::Mutex<Connection>,
    pub max_profiles: usize,
    /// Throttle on the endpoints that write profile state (see watch.rs).
    pub write_limit: crate::watch::WriteLimit,
    pub db: tokio::sync::Mutex<Connection>,
    pub update_id: AtomicU32,
    /// Leaf counts per browse container, generation-keyed on update_id.
    pub counts: std::sync::Mutex<crate::counts::Cache<i64>>,
    /// Pictures for the folders that only sort things.
    pub studio: folders::Studio,
    pub uuid: String,
    pub friendly_name: String,
    pub base_url: String,
    /// (120px icon bytes, 48px icon bytes, whether user-supplied).
    pub icon: (Vec<u8>, Vec<u8>, bool),
    pub recent_count: usize,
    /// Most entries the continue-watching gallery shows on one page.
    pub continue_count: usize,
    pub ffmpeg: String,
    pub ffprobe: String,
    pub vtt_cache: std::path::PathBuf,
    /// The HTTPS listener, when configured.
    pub tls: Option<TlsInfo>,
    /// Subtitle extractions in progress, by file id. The first request
    /// spawns one detached ffmpeg and parks a receiver here; every later
    /// request for the same file awaits that receiver instead of starting
    /// another ffmpeg. The entry is removed (after the cache file lands)
    /// just before the sender is dropped, which is what wakes the waiters.
    pub subs_inflight: std::sync::Mutex<std::collections::HashMap<i64, tokio::sync::watch::Receiver<()>>>,
    /// GENA subscribers and the ring that wakes their NOTIFYs (gena.rs).
    pub events: crate::gena::Publisher,
    /// Permits for ffprobe/ffmpeg children (see text_sub_stream): the
    /// cap on how many a flood of requests can have running at once. By
    /// handle, so an audio stream can carry its permit for as long as
    /// its ffmpeg runs (see serve_audio).
    pub probes: Arc<tokio::sync::Semaphore>,
}

pub struct TlsInfo {
    pub hostname: String,
    pub port: u16,
    pub redirect_pages: bool,
}

impl TlsInfo {
    /// "https://host" or "https://host:port".
    pub fn origin(&self) -> String {
        if self.port == 443 {
            format!("https://{}", self.hostname)
        } else {
            format!("https://{}:{}", self.hostname, self.port)
        }
    }
}

/// Request extension marking requests that arrived over the HTTPS listener.
#[derive(Clone, Copy)]
pub struct Https;

/// The same routes as `router`, with every request marked as HTTPS.
pub fn router_tls(state: Arc<AppState>) -> Router {
    router(state).layer(middleware::from_fn(|mut req: Request, next: Next| async move {
        req.extensions_mut().insert(Https);
        next.run(req).await
    }))
}

/// Absolute URL prefix for links that leave the page (playlists): the
/// host the client actually used when over HTTPS, else the canonical
/// UPnP base URL.
pub(crate) fn request_base_url(state: &AppState, headers: &HeaderMap, https: bool) -> String {
    if !https {
        return state.base_url.clone();
    }
    match headers.get(header::HOST).and_then(|h| h.to_str().ok()) {
        Some(host) if !host.is_empty() => format!("https://{host}"),
        _ => state.tls.as_ref().map(TlsInfo::origin).unwrap_or_else(|| state.base_url.clone()),
    }
}

/// With `redirect_pages`, HTML page requests on the plain listener go to
/// the HTTPS origin. Everything UPnP clients fetch (device.xml, control,
/// /media, /art, playlists, icons) is left alone.
async fn redirect_pages(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if let Some(tls) = state.tls.as_ref().filter(|t| t.redirect_pages) {
        let path = req.uri().path();
        let is_page = path == "/"
            || path == "/browse"
            || path.starts_with("/browse/")
            || path.starts_with("/item/")
            || path.starts_with("/play/")
            || path.starts_with("/captions/")
            || path == "/search"
            || path == "/profiles";
        if is_page && req.method() == Method::GET && req.extensions().get::<Https>().is_none() {
            let rest = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/");
            return Redirect::temporary(&format!("{}{rest}", tls.origin())).into_response();
        }
    }
    next.run(req).await
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/device.xml", get(device_xml))
        .route("/scpd/cds.xml", get(|| async { xml_response(xml::CDS_SCPD.to_string()) }))
        .route("/scpd/cms.xml", get(|| async { xml_response(xml::CMS_SCPD.to_string()) }))
        .route("/control/cds", post(cds_control))
        .route("/control/cms", post(cms_control))
        .route("/event/cds", any(crate::gena::cds))
        .route("/event/cms", any(crate::gena::cms))
        .route("/media/{id}", get(serve_media))
        .route("/art/{id}", get(serve_art))
        .route("/art/{id}/og.jpg", get(serve_art_og))
        .route("/folder-art/{id}/{file}", get(folders::serve))
        .route("/icon/120.png", get(|State(s): State<Arc<AppState>>| async move { icon_response(s.icon.0.clone()) }))
        .route("/icon/48.png", get(|State(s): State<Arc<AppState>>| async move { icon_response(s.icon.1.clone()) }))
        // Browsers ask for these by convention; same icon as the UPnP device.
        .route("/favicon.ico", get(|State(s): State<Arc<AppState>>| async move { icon_response(s.icon.1.clone()) }))
        .route("/apple-touch-icon.png", get(|State(s): State<Arc<AppState>>| async move { icon_response(s.icon.0.clone()) }))
        .route("/apple-touch-icon-precomposed.png", get(|State(s): State<Arc<AppState>>| async move { icon_response(s.icon.0.clone()) }))
        // The root is the library itself; /browse stays as an alias.
        .route(
            "/",
            get(|s: State<Arc<AppState>>, h: HeaderMap, https: Option<Extension<Https>>| {
                browse_page(s, Path("0".into()), Query(BrowseQuery::default()), h, https)
            }),
        )
        .route(
            "/playlist.m3u",
            get(|s: State<Arc<AppState>>, h: HeaderMap, https: Option<Extension<Https>>| {
                playlist(s, Path("all".into()), h, https)
            }),
        )
        .route("/playlist/{section}", get(playlist))
        .route("/playlist/id/{oid}", get(playlist_by_id))
        .route(
            "/browse",
            get(|s: State<Arc<AppState>>, h: HeaderMap, https: Option<Extension<Https>>| {
                browse_page(s, Path("0".into()), Query(BrowseQuery::default()), h, https)
            }),
        )
        .route("/browse/{oid}", get(browse_page))
        .route("/item/{id}", get(item_page))
        .route("/search", get(search_page))
        .route("/playlist/search", get(search_playlist))
        .route("/play/{id}", get(play_page))
        .route("/captions/{id}", get(captions_page))
        .route("/card/{id}", get(card_fragment))
        .route("/subs/{id}", get(serve_subs))
        .route("/audio/{id}", get(serve_audio))
        .route("/api/captions", get(api_captions))
        // Viewer profiles and watch state (see watch.rs).
        .route("/profiles", get(crate::watch::profiles_page))
        .route("/profiles/select", post(crate::watch::select))
        .route("/profiles/add", post(crate::watch::add))
        .route("/profiles/delete", post(crate::watch::delete))
        .route("/profiles/leave", post(crate::watch::leave))
        .route("/api/watch", get(crate::watch::api_watch_state).post(crate::watch::api_watch))
        .route("/api/seen", post(crate::watch::api_seen))
        .route("/api/dismiss", post(crate::watch::api_dismiss))
        .route("/api/forget", post(crate::watch::api_forget))
        .layer(middleware::from_fn_with_state(state.clone(), redirect_pages))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// Defence in depth on every response: no MIME sniffing (a share file
/// served as an image can never be reinterpreted as a document), no
/// framing, no referrer leakage, and a Content-Security-Policy that
/// permits exactly the inline scripts the pages carry — by hash — so an
/// escaping slip anywhere in the format!-built pages cannot run script.
/// On XML and media responses the headers are inert.
async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    if let Ok(value) = HeaderValue::from_str(csp()) {
        h.insert(header::CONTENT_SECURITY_POLICY, value);
    }
    res
}

/// The policy, built once: the SHA-256 of the player script's body is
/// what lets it run; inline styles stay allowed (the pages lean on
/// style attributes, which cannot execute anything); blob: covers the
/// subtitle track attached from an extraction fetch.
fn csp() -> &'static str {
    static CSP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CSP.get_or_init(|| {
        use base64::Engine;
        let hashes: Vec<String> = [PLAYER_SCRIPT, CC_PANEL_SCRIPT, CAPTIONS_SCRIPT, CARDS_SCRIPT, crate::watch::WATCH_SCRIPT, crate::watch::REMOVE_SCRIPT, crate::watch::CONTINUE_SCRIPT]
            .iter()
            .map(|script| {
                let body = script
                    .strip_prefix("<script>")
                    .and_then(|s| s.strip_suffix("</script>"))
                    .unwrap_or(script);
                let digest = ring::digest::digest(&ring::digest::SHA256, body.as_bytes());
                format!("'sha256-{}'", base64::engine::general_purpose::STANDARD.encode(digest.as_ref()))
            })
            .collect();
        format!(
            "default-src 'self'; script-src {}; style-src 'self' 'unsafe-inline'; \
             img-src 'self'; media-src 'self' blob:; connect-src 'self'; object-src 'none'; \
             base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
            hashes.join(" ")
        )
    })
}

/// An IMDb title id fit to print and link: "tt" plus 7–9 digits and
/// nothing else. Sidecar .nfo files are writable by anything that can
/// reach the share, so the id is validated where it is rendered.
pub(crate) fn imdb_title_id(id: &str) -> Option<&str> {
    let digits = id.strip_prefix("tt")?;
    ((7..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

/// The image types the art routes serve, told apart by magic bytes: the
/// MIME comes from the bytes, never from a tag or a file extension that
/// something on the share chose (an APIC frame declaring text/html would
/// otherwise have a browser render its payload on this origin).
fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

fn xml_response(body: String) -> Response {
    (
        [(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")],
        body,
    )
        .into_response()
}

async fn device_xml(State(state): State<Arc<AppState>>) -> Response {
    xml_response(xml::device_description(
        &state.uuid,
        &state.friendly_name,
        &state.base_url,
        state.icon.2,
    ))
}

/// The most search results in one answer, so a one-letter query can't
/// build an unbounded page or DIDL document. The number of matches given
/// with them is always the whole one, and Search pages to the end.
const SEARCH_LIMIT: usize = 500;

#[derive(serde::Deserialize)]
struct SearchQuery {
    /// Named "mq", not "q": browsers key saved form history by field name,
    /// and "q" is the web's universal search-box name, so the dropdown
    /// filled with queries typed into other sites entirely.
    #[serde(rename = "mq", default)]
    q: String,
    /// ObjectID of the container to search within ("0" = everything).
    #[serde(rename = "in", default)]
    scope: String,
}

/// Whether a kind's items are of any of the classes a search names, or of
/// one derived from them. None named admits everything. Part of a name
/// ("videoItem", as `contains` clauses have it) matches anywhere.
fn class_allows(classes: &[String], kind: media_db::MediaKind) -> bool {
    let ours = didl::item_class(kind);
    classes.is_empty()
        || classes.iter().any(|class| match ours.strip_prefix(class.as_str()) {
            Some(rest) => rest.is_empty() || rest.starts_with('.'),
            None => !class.starts_with("object") && ours.contains(class.as_str()),
        })
}

/// Everything a search term is matched against. Not an episode's genre:
/// it is the whole series', and "comedy" would bring every episode of each.
fn search_haystack(item: &media_db::BrowseItem) -> String {
    let mut hay = item.title.to_lowercase();
    for extra in [
        &item.series,
        &item.artist,
        &item.album,
        if item.kind == media_db::MediaKind::Tv { &None } else { &item.genre },
        &item.director,
    ] {
        if let Some(value) = extra {
            hay.push(' ');
            hay.push_str(&value.to_lowercase());
        }
    }
    if let Some(year) = item.year {
        hay.push(' ');
        hay.push_str(&year.to_string());
    }
    hay
}

/// Items anywhere under `scope` matching every term (AND, case-insensitive
/// substrings). Reuses the playlist flatten, so any node of the virtual
/// tree — a genre, a series, a decade, the root — can be a search scope.
/// All of them, by title and then id: the same order every time, for
/// answers that hold only some.
fn search_scope(
    conn: &Connection,
    scope: &ObjectId,
    terms: &[String],
    classes: &[String],
    recent_count: usize,
) -> anyhow::Result<Vec<media_db::BrowseItem>> {
    let mut seen = std::collections::HashSet::new();
    let mut all = Vec::new();
    flatten_items(conn, scope, recent_count, 5, &mut seen, &mut all)?;
    let mut hits: Vec<media_db::BrowseItem> = all
        .into_iter()
        .filter(|i| class_allows(classes, i.kind))
        .filter(|i| {
            let hay = search_haystack(i);
            terms.iter().all(|t| hay.contains(t.as_str()))
        })
        .map(|mut i| {
            i.title = playlist_title(&i);
            i
        })
        .collect();
    hits.sort_by_cached_key(|i| (i.title.to_lowercase(), i.file_id));
    Ok(hits)
}

/// How many distinct terms a search honours. Every item in scope is
/// checked against every term, so a request with thousands of quoted
/// literals must not multiply into thousands of passes over the catalog.
const MAX_TERMS: usize = 12;

fn limit_terms(mut terms: Vec<String>) -> Vec<String> {
    terms.sort();
    terms.dedup();
    terms.truncate(MAX_TERMS);
    terms
}

fn query_terms(q: &str) -> Vec<String> {
    limit_terms(q.split_whitespace().map(|t| t.to_lowercase()).collect())
}

/// Extract terms and class constraints from a ContentDirectory
/// SearchCriteria expression. The full grammar is a boolean expression
/// language; clients in practice send `dc:title contains "x"` clauses
/// optionally ANDed with an `upnp:class` constraint. Quoted operands
/// become search terms, upnp:class operands the classes any of which will
/// do, each with those derived from it whatever the operator, and anything
/// else is ignored — widening results rather than failing.
fn parse_search_criteria(criteria: &str) -> (Vec<String>, Vec<String>) {
    let text = criteria.trim();
    let mut terms = Vec::new();
    let mut classes = Vec::new();
    let mut cursor = 0usize;
    let mut last_end = 0usize;
    while let Some(rel) = text[cursor..].find('"') {
        let start = cursor + rel;
        let Some(end_rel) = text[start + 1..].find('"') else { break };
        let end = start + 1 + end_rel;
        let literal = &text[start + 1..end];
        let preceding = &text[last_end..start];
        if literal.is_empty() || literal == "*" {
            // Anything will do.
        } else if preceding.contains("upnp:class") {
            classes.push(literal.to_string());
        } else {
            terms.push(literal.to_lowercase());
        }
        last_end = end + 1;
        cursor = end + 1;
    }
    (limit_terms(terms), limit_terms(classes))
}

/// Whether a child is worth walking when flattening its parent. A section
/// exposes the same items through many views — All Movies, Recently Added,
/// By Year, By Decade, By Genre, By Director, By Franchise, By Rating,
/// Folders — so walking all of them visits every movie six to nine times
/// and discards all but the first. One exhaustive view per section covers
/// the same items at a fraction of the cost. Every other node's children
/// are already disjoint, so they are walked as-is.
///
/// Note this also drops alternate renditions (a second copy of a movie is
/// merged away in All Movies but listed separately under Folders), which
/// is what you want here: one entry per work, not per file.
fn covering_child(parent: &ObjectId, child: &ObjectId) -> bool {
    use ObjectId::*;
    match (parent, child) {
        (Movies, MoviesAll) => true,
        (Movies, _) => false,
        (Music, MusicAlbums) => true,
        (Music, _) => false,
        (Tv, TvSeries(_)) => true,
        (Tv, _) => false,
        _ => true,
    }
}

/// Recursively collect the playable items under a tree node, deduplicated
/// by file id (an item reachable through several views appears once, at
/// its first-seen position).
pub(crate) fn flatten_items(
    conn: &Connection,
    oid: &ObjectId,
    recent_count: usize,
    depth: usize,
    seen: &mut std::collections::HashSet<i64>,
    out: &mut Vec<media_db::BrowseItem>,
) -> anyhow::Result<()> {
    for entry in tree::browse_children(conn, oid, recent_count)? {
        match entry {
            tree::Entry::Item { item, .. } => {
                if seen.insert(item.file_id) {
                    out.push(item);
                }
            }
            tree::Entry::Container { id, .. } => {
                if depth > 0 {
                    if let Some(child) = ObjectId::parse(&id) {
                        if covering_child(oid, &child) {
                            flatten_items(conn, &child, recent_count, depth - 1, seen, out)?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Fully-qualified playlist titles: flattened lists lose their container
/// context, so TV and music entries carry it themselves.
fn playlist_title(item: &media_db::BrowseItem) -> String {
    match item.kind {
        media_db::MediaKind::Tv => {
            // Items collected from Recently Added arrive already qualified
            // ("Series SxxEyy - Title"); qualifying again would repeat the
            // series. Detect that and leave them alone.
            if let Some(series) = &item.series {
                if item.title.starts_with(series.as_str()) {
                    return item.title.clone();
                }
            }
            // Season-view items arrive pre-decorated as "NN - Title";
            // drop that so the qualified form doesn't number twice.
            let mut episode = item.clone();
            if let Some(n) = episode.episode {
                if let Some(rest) = episode.title.strip_prefix(&format!("{n:02} - ")) {
                    episode.title = rest.to_string();
                }
            }
            tree::recent_tv_title(&episode)
        }
        media_db::MediaKind::Music => {
            if let Some(artist) = &item.artist {
                if item.title.starts_with(artist.as_str()) {
                    return item.title.clone();
                }
            }
            tree::recent_track_title(item)
        }
        media_db::MediaKind::Movies => match item.year {
            Some(year) if !item.title.ends_with(&format!("({year})")) => {
                format!("{} ({year})", item.title)
            }
            _ => item.title.clone(),
        },
    }
}

fn render_m3u(base_url: &str, entries: &[media_db::BrowseItem]) -> Response {
    let mut out = String::from("#EXTM3U\n");
    for item in entries {
        let secs = item.duration_ms.map(|ms| ms / 1000).unwrap_or(-1);
        let title = playlist_title(item).replace(['\n', '\r'], " ");
        out.push_str(&format!("#EXTINF:{secs},{title}\n{base_url}/media/{}\n", item.file_id));
    }
    (
        [(header::CONTENT_TYPE, "audio/x-mpegurl; charset=utf-8")],
        out,
    )
        .into_response()
}

/// M3U for any node of the virtual tree, by its object id.
async fn playlist_by_id(
    State(state): State<Arc<AppState>>,
    Path(oid): Path<String>,
    headers: HeaderMap,
    https: Option<Extension<Https>>,
) -> Response {
    let base = request_base_url(&state, &headers, https.is_some());
    let oid = oid.trim_end_matches(".m3u");
    let Some(node) = ObjectId::parse(oid) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let conn = state.db.lock().await;
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    let result = flatten_items(&conn, &node, state.recent_count, 5, &mut seen, &mut entries);
    drop(conn);
    match result {
        Ok(()) => render_m3u(&base, &entries),
        Err(err) => {
            tracing::warn!("playlist {oid}: {err:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Discovery-free fallback: the catalog as M3U, playable by anything that
/// can open a URL — no SSDP involved. Friendly aliases over the tree.
async fn playlist(
    State(state): State<Arc<AppState>>,
    Path(section): Path<String>,
    headers: HeaderMap,
    https: Option<Extension<Https>>,
) -> Response {
    let base = request_base_url(&state, &headers, https.is_some());
    let node = match section.trim_end_matches(".m3u") {
        "all" => ObjectId::Root,
        "movies" => ObjectId::Movies,
        "tv" => ObjectId::Tv,
        "music" => ObjectId::Music,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let conn = state.db.lock().await;
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    let result = flatten_items(&conn, &node, state.recent_count, 5, &mut seen, &mut entries);
    drop(conn);
    match result {
        Ok(()) => render_m3u(&base, &entries),
        Err(err) => {
            tracing::warn!("playlist {section}: {err:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Search results page, scoped to a container and everything below it.
async fn search_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<SearchQuery>,
) -> Response {
    let scope_id = if q.scope.is_empty() { "0".to_string() } else { q.scope.clone() };
    let Some(scope) = ObjectId::parse(&scope_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let terms = query_terms(&q.q);
    let conn = state.db.lock().await;
    let scope_title = tree::browse_metadata(&conn, &scope)
        .ok()
        .map(|e| match e {
            tree::Entry::Container { title, .. } if scope != ObjectId::Root => browse::heading(&scope, &title),
            tree::Entry::Container { .. } => "the library".to_string(),
            tree::Entry::Item { item, .. } => item.title,
        })
        .unwrap_or_else(|| "the library".to_string());
    let profile = crate::watch::current(&state, &headers);
    let bar = ui::bar(&conn, ui::Tab::None, (&scope, &scope_title, &q.q), profile.as_ref());
    let hits = if terms.is_empty() {
        Ok(Vec::new())
    } else {
        search_scope(&conn, &scope, &terms, &[], state.recent_count)
    };
    drop(conn);
    let mut hits = match hits {
        Ok(h) => h,
        Err(err) => {
            tracing::warn!("search {:?} in {scope_id}: {err:#}", q.q);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let total = hits.len();
    hits.truncate(SEARCH_LIMIT);

    let states = profile.as_ref().map(|p| crate::watch::states_for(&state, p, hits.iter()));
    // Films as posters, then episodes and songs as rows.
    let (films, others): (Vec<_>, Vec<_>) =
        hits.iter().cloned().partition(|i| i.kind == media_db::MediaKind::Movies);
    let wall = if films.is_empty() {
        String::new()
    } else {
        let tiles: String = films.iter().map(|f| ui::film_tile(f, states.as_ref())).collect();
        format!("<div class=\"wall\">{tiles}</div>")
    };
    let rows = browse::rows_html(&others, states.as_ref());
    let results = if wall.is_empty() || rows.is_empty() {
        format!("{wall}{rows}")
    } else {
        format!(
            "<section><div class=\"head\"><h2>Films</h2></div>{wall}</section>\
             <section><div class=\"head\"><h2>Episodes and songs</h2></div>{rows}</section>"
        )
    };
    let summary = if terms.is_empty() {
        "Enter a search term.".to_string()
    } else if hits.is_empty() {
        format!("No matches in {}.", xml_escape(&scope_title))
    } else {
        let capped = if hits.len() < total {
            format!(" (showing the first {})", hits.len())
        } else {
            String::new()
        };
        format!(
            "{total} match{} in {}{capped}",
            if total == 1 { "" } else { "es" },
            xml_escape(&scope_title)
        )
    };
    // A search within a container that isn't what was wanted is one click
    // from the whole library.
    let wider = if scope == ObjectId::Root || terms.is_empty() {
        String::new()
    } else {
        let words = url_words(&q.q);
        format!(
            "<p class=\"crumb\"><a href=\"/browse/{}\">← {}</a> &nbsp; <a href=\"/search?in=0&amp;mq={words}\">Search everything</a></p>",
            xml_escape(&scope_id),
            xml_escape(&scope_title)
        )
    };
    let body = format!(
        "<main>{wider}<div class=\"listing\"><h1>Search</h1><span class=\"n\">{summary}</span></div>{results}</main>"
    );
    let html = format!(
        "{}<body>{bar}{body}{}{PAGE_CLOSE}",
        page_head("Search", ""),
        scripts_for(&body)
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

/// Words as they go into a link's query string.
fn url_words(words: &str) -> String {
    words
        .bytes()
        .map(|b| match b {
            b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The scripts a page's markup calls for: the hover cards, and the seen
/// ticks and Continue watching buttons.
pub(crate) fn scripts_for(body: &str) -> String {
    let cards = if body.contains("data-card=") { CARDS_SCRIPT } else { "" };
    let watch = ["data-seen=", "data-dismiss=", "data-forget="].iter().any(|a| body.contains(a));
    format!("{cards}{}", if watch { crate::watch::WATCH_SCRIPT } else { "" })
}

/// The search results the page shows, as an M3U.
async fn search_playlist(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SearchQuery>,
    headers: HeaderMap,
    https: Option<Extension<Https>>,
) -> Response {
    let base = request_base_url(&state, &headers, https.is_some());
    let scope_id = if q.scope.is_empty() { "0".to_string() } else { q.scope.clone() };
    let Some(scope) = ObjectId::parse(&scope_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let terms = query_terms(&q.q);
    if terms.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let conn = state.db.lock().await;
    let hits = search_scope(&conn, &scope, &terms, &[], state.recent_count);
    drop(conn);
    match hits {
        Ok(entries) => render_m3u(&base, &entries[..entries.len().min(SEARCH_LIMIT)]),
        Err(err) => {
            tracing::warn!("search playlist: {err:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}


/// An item's art URL, versioned by its extraction time when known so the
/// response can be cached for a year: artwork changes re-extract the
/// file, which changes the version and so the URL.
pub(crate) fn art_url(item: &media_db::BrowseItem) -> String {
    let id = item.art_file_id.unwrap_or(item.file_id);
    match item.art_version {
        Some(v) => format!("/art/{id}?v={v}"),
        None => format!("/art/{id}"),
    }
}


/// "2001-10-14" as "14 October 2001"; a bare year, or anything else, as
/// it is.
pub(crate) fn long_date(iso: &str) -> String {
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June",
        "July", "August", "September", "October", "November", "December",
    ];
    let parts: Vec<&str> = iso.split('-').collect();
    if let [y, m, d] = parts[..] {
        if let (Ok(m), Ok(d)) = (m.parse::<usize>(), d.parse::<u32>()) {
            if (1..=12).contains(&m) {
                return format!("{d} {} {y}", MONTHS[m - 1]);
            }
        }
    }
    iso.to_string()
}

fn srt_to_vtt(srt: &str) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for line in srt.lines() {
        let line = line.trim_end_matches('\r');
        if line.contains("-->") {
            out.push_str(&line.replace(',', "."));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn vtt_response(body: String) -> Response {
    ([(header::CONTENT_TYPE, "text/vtt; charset=utf-8")], body).into_response()
}

/// The WebVTT with speakers from the media file's `.rttm` sidecar (a
/// diarization, see media_db::rttm) written in as voice spans, segments
/// the diarizer scored below its confidence floor left out; the text
/// untouched when there is no such sidecar. Read at request time, like
/// the .srt, so a sidecar that arrives or changes shows on the next load.
fn with_speakers(media: &std::path::Path, vtt: String) -> String {
    let rttm = media.with_extension("rttm");
    match sidecar::read_text_capped(&rttm, sidecar::MAX_TEXT) {
        Ok(text) => media_db::rttm::tag_vtt(&vtt, &media_db::rttm::confident(media_db::rttm::parse(&text))),
        Err(_) => vtt,
    }
}

/// The identity of a media file for the subtitle caches: its size and
/// mtime, as text. Enrichment rewrites a file keeping its mtime on
/// purpose (loudness, the stereo twin, the timing repair), so an mtime
/// alone cannot tell a rewritten file from the one that was probed; the
/// size changes every time.
fn media_stamp(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{}:{}.{:09}", meta.len(), mtime.as_secs(), mtime.subsec_nanos()))
}

/// What a file carries by way of embedded subtitles: a text track worth
/// showing (its ordinal among subtitle streams — full English captions,
/// SDH preferred, forced tracks last; see media_db::subtitles), only
/// bitmap tracks (PGS/VobSub, which players like VLC draw but can't
/// become WebVTT), or nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmbeddedSubs {
    None,
    Text(usize),
    BitmapOnly,
}

/// The answer is remembered as `{id}.subs` beside the VTT cache ("none",
/// "bitmap", or the ordinal), good while newer than the media file, so a
/// program costs one probe rather than one per page view; and probes take
/// a permit from `state.probes`, the small semaphore every ffmpeg/ffprobe
/// spawn shares, so a burst of requests queues instead of forking a
/// process apiece.
async fn embedded_subs(state: &AppState, id: i64, path: &std::path::Path) -> EmbeddedSubs {
    let marker = state.vtt_cache.join(format!("{id}.subs"));
    // An earlier build kept "none" as an empty `{id}.nosubs`, written for
    // bitmap-only files too; it is not trusted, only tidied away.
    let _ = std::fs::remove_file(state.vtt_cache.join(format!("{id}.nosubs")));
    // The marker names the file it describes (size and mtime) on its
    // first line and the answer on its second; one from an earlier
    // build, with the answer alone, is probed again.
    let stamp = media_stamp(path);
    if let (Some(stamp), Ok(text)) = (&stamp, std::fs::read_to_string(&marker)) {
        let mut lines = text.lines();
        if lines.next() == Some(stamp.as_str()) {
            match lines.next().unwrap_or("").trim() {
                "none" => return EmbeddedSubs::None,
                "bitmap" => return EmbeddedSubs::BitmapOnly,
                n => {
                    if let Ok(ordinal) = n.parse::<usize>() {
                        return EmbeddedSubs::Text(ordinal);
                    }
                }
            }
        }
    }
    let Ok(_permit) = state.probes.acquire().await else { return EmbeddedSubs::None };
    let Ok(out) = tokio::process::Command::new(&state.ffprobe)
        .args(media_db::subtitles::ffprobe_args())
        .arg(path)
        .output()
        .await
    else {
        return EmbeddedSubs::None;
    };
    if !out.status.success() {
        return EmbeddedSubs::None;
    }
    let tracks = media_db::subtitles::parse_ffprobe(&String::from_utf8_lossy(&out.stdout));
    let found = match media_db::subtitles::best_text_track(&tracks) {
        Some(t) => EmbeddedSubs::Text(t.ordinal),
        None if tracks.is_empty() => EmbeddedSubs::None,
        None => EmbeddedSubs::BitmapOnly,
    };
    let record = match found {
        EmbeddedSubs::None => "none".to_string(),
        EmbeddedSubs::BitmapOnly => "bitmap".to_string(),
        EmbeddedSubs::Text(n) => n.to_string(),
    };
    // Stamped as the file was before the probe, so a rewrite that lands
    // during the probe leaves a marker that no longer matches.
    if let Some(stamp) = stamp {
        let _ = std::fs::write(&marker, format!("{stamp}\n{record}\n"));
    }
    found
}

/// The text track the web player can use, if any (see embedded_subs).
async fn text_sub_stream(state: &AppState, id: i64, path: &std::path::Path) -> Option<usize> {
    match embedded_subs(state, id, path).await {
        EmbeddedSubs::Text(n) => Some(n),
        _ => None,
    }
}

/// Subtitles as WebVTT: the .srt sidecar when present, else the embedded
/// track extracted with ffmpeg (demux-only) and cached beside the catalog.
async fn serve_subs(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Ok(id) = id.trim_end_matches(".vtt").parse::<i64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let servable = {
        let conn = state.db.lock().await;
        files::servable(&conn, id)
    };
    let Ok(Some(servable)) = servable else {
        return StatusCode::NOT_FOUND.into_response();
    };

    // 1. Sidecar .srt, converted on the fly.
    let srt_path = servable.abs_path.with_extension("srt");
    if let Ok(bytes) = sidecar::read_capped(&srt_path, sidecar::MAX_TEXT) {
        if let Some(text) = media_db::textenc::decode_subtitle_text(&bytes) {
            return vtt_response(with_speakers(&servable.abs_path, srt_to_vtt(&text)));
        }
    }

    // 2. Cached extraction, unless the media file changed since: the
    // `.src` beside the cache names the file (size and mtime) the text
    // came from.
    let cache = state.vtt_cache.join(format!("{id}.vtt"));
    let current = media_stamp(&servable.abs_path);
    let recorded = std::fs::read_to_string(cache.with_extension("vtt.src")).ok();
    if current.is_some() && recorded.as_deref().map(str::trim) == current.as_deref() {
        if let Ok(body) = std::fs::read_to_string(&cache) {
            return vtt_response(with_speakers(&servable.abs_path, body));
        }
    }

    // 3. Extract (or join an extraction already running for this file),
    // then serve whatever it left in the cache.
    let mut rx = {
        let mut inflight = state.subs_inflight.lock().unwrap_or_else(|e| e.into_inner());
        match inflight.get(&id) {
            Some(rx) => rx.clone(),
            None => {
                let (tx, rx) = tokio::sync::watch::channel(());
                inflight.insert(id, rx.clone());
                let state = state.clone();
                let path = servable.abs_path.clone();
                let cache = cache.clone();
                // Detached from the request: a client that navigates away
                // mid-extraction (closing the connection) must not kill the
                // ffmpeg that everyone else is waiting on.
                tokio::spawn(async move {
                    extract_subs(&state, id, &path, &cache).await;
                    state
                        .subs_inflight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    drop(tx);
                });
                rx
            }
        }
    };
    // Err once the sender is dropped, i.e. the extraction finished.
    let _ = rx.changed().await;
    match std::fs::read_to_string(&cache) {
        Ok(body) => vtt_response(with_speakers(&servable.abs_path, body)),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Which audio stream carries the dialogue, and how many channels it
/// has: the stream flagged default when there is one, else the widest —
/// the same choice ffmpeg makes on its own, made here so the channel
/// count that decides the centre-channel filter belongs to the stream
/// that is then mapped. (ordinal among audio streams, channels)
async fn dialogue_stream(state: &AppState, path: &std::path::Path) -> Option<(usize, u32)> {
    let out = tokio::process::Command::new(&state.ffprobe)
        .args(["-v", "error", "-select_streams", "a", "-show_entries",
               "stream=channels:stream_disposition=default", "-of", "default=noprint_wrappers=1"])
        .arg(path)
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut streams: Vec<(u32, bool)> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(n) = line.strip_prefix("channels=") {
            streams.push((n.trim().parse().unwrap_or(0), false));
        } else if let Some(d) = line.strip_prefix("DISPOSITION:default=") {
            if let Some(last) = streams.last_mut() {
                last.1 = d.trim() == "1";
            }
        }
    }
    let pick = streams
        .iter()
        .position(|s| s.1)
        .or_else(|| (0..streams.len()).max_by_key(|&i| streams[i].0))?;
    Some((pick, streams[pick].0))
}

#[derive(serde::Deserialize)]
struct AudioQuery {
    /// "center": the centre channel alone when the stream has one (a
    /// surround mix keeps its dialogue there); otherwise a mono downmix.
    channel: Option<String>,
    /// Sample rate, 8000–48000; 16000 (what speech models want) by default.
    rate: Option<u32>,
}

/// The dialogue track as mono FLAC for analysis off this host — a
/// diarizer or aligner on another machine wants a few dozen megabytes
/// of speech-rate audio, not the multi-gigabyte file it sits in.
/// ffmpeg decodes, downmixes and resamples straight into the response;
/// nothing is cached, and a client that goes away takes its ffmpeg with
/// it (kill_on_drop). The stream holds one of the shared ffmpeg permits
/// for as long as it runs. The first bytes are awaited before the
/// response starts, so a file ffmpeg cannot read is a 502 with its
/// complaint rather than an empty 200.
async fn serve_audio(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<AudioQuery>,
) -> Response {
    let Ok(id) = id.trim_end_matches(".flac").parse::<i64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let servable = {
        let conn = state.db.lock().await;
        files::servable(&conn, id)
    };
    let Ok(Some(servable)) = servable else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let rate = q.rate.unwrap_or(16_000);
    if !(8_000..=48_000).contains(&rate) {
        return (StatusCode::BAD_REQUEST, "rate must be 8000–48000").into_response();
    }
    let centre = matches!(q.channel.as_deref(), Some("center") | Some("centre"));

    let Ok(permit) = state.probes.clone().acquire_owned().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some((ordinal, channels)) = dialogue_stream(&state, &servable.abs_path).await else {
        return (StatusCode::NOT_FOUND, "no audio stream").into_response();
    };
    let mut cmd = tokio::process::Command::new(&state.ffmpeg);
    cmd.args(["-v", "error", "-nostdin", "-i"])
        .arg(&servable.abs_path)
        .args(["-map", &format!("0:a:{ordinal}"), "-vn", "-sn", "-dn"]);
    // 5.1 and wider carry dialogue in the front centre; anything narrower
    // has no such channel and folds down instead.
    if centre && channels >= 6 {
        cmd.args(["-af", "pan=mono|c0=FC"]);
    } else {
        cmd.args(["-ac", "1"]);
    }
    cmd.args(["-ar", &rate.to_string(), "-c:a", "flac", "-f", "flac", "-"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!("ffmpeg unavailable for audio of {id}: {err}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let Some(mut stdout) = child.stdout.take() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    // The first chunk decides whether there is a stream at all.
    let mut first = vec![0u8; 64 * 1024];
    let n = match tokio::io::AsyncReadExt::read(&mut stdout, &mut first).await {
        Ok(n) => n,
        Err(err) => {
            tracing::warn!("reading ffmpeg audio for {id}: {err}");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    if n == 0 {
        let out = child.wait_with_output().await;
        let why = out
            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
            .unwrap_or_default();
        tracing::warn!("ffmpeg produced no audio for {id}: {why}");
        return (StatusCode::BAD_GATEWAY, format!("ffmpeg produced no audio: {why}")).into_response();
    }
    first.truncate(n);
    let reader = AudioPipe { first, stdout, _child: child, _permit: permit };
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(reader));
    let name = servable
        .abs_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| id.to_string());
    let disposition = format!(
        "inline; filename=\"{}.flac\"",
        name.replace(['"', '\\'], "_").chars().filter(|c| !c.is_control()).collect::<String>()
    );
    let mut res = Response::new(body);
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/flac"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    res
}

/// ffmpeg's stdout as the response body: the chunk already read, then
/// the pipe. Owning the child and the permit, it ends both when the body
/// is dropped — at the end of the stream or when the client goes away.
struct AudioPipe {
    first: Vec<u8>,
    stdout: tokio::process::ChildStdout,
    _child: tokio::process::Child,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl tokio::io::AsyncRead for AudioPipe {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.first.is_empty() {
            let n = this.first.len().min(buf.remaining());
            buf.put_slice(&this.first[..n]);
            this.first.drain(..n);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.stdout).poll_read(cx, buf)
    }
}

#[derive(serde::Serialize)]
struct CaptionEntry {
    id: i64,
    kind: &'static str,
    /// The root's path as this host mounts it, and the path beneath it.
    root: String,
    path: String,
    duration_ms: Option<i64>,
    /// A same-name .srt sidecar beside the video.
    srt: bool,
    /// A same-name .rttm sidecar (speakers, see media_db::rttm).
    rttm: bool,
    /// Where the dialogue track streams from (see serve_audio).
    audio: String,
}

/// Every video with its sidecar state, as JSON, for an analysis worker
/// deciding what to fetch: the root path and relative path together
/// name the file, so the worker can write its own sidecar beside it
/// over the share.
async fn api_captions(State(state): State<Arc<AppState>>) -> Response {
    let videos = {
        let conn = state.db.lock().await;
        files::video_locations(&conn)
    };
    let videos = match videos {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!("listing videos: {err}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let entries: Vec<CaptionEntry> = tokio::task::spawn_blocking(move || {
        videos
            .into_iter()
            .map(|v| {
                let abs = std::path::Path::new(&v.root_path).join(&v.rel_path);
                CaptionEntry {
                    id: v.file_id,
                    kind: v.kind.as_str(),
                    root: v.root_path,
                    path: v.rel_path,
                    duration_ms: v.duration_ms,
                    srt: sidecar::is_regular_within(&abs.with_extension("srt"), sidecar::MAX_TEXT),
                    rttm: sidecar::is_regular_within(&abs.with_extension("rttm"), sidecar::MAX_TEXT),
                    audio: format!("/audio/{}.flac", v.file_id),
                }
            })
            .collect()
    })
    .await
    .unwrap_or_default();
    match serde_json::to_vec(&entries) {
        Ok(body) => (
            [(header::CONTENT_TYPE, "application/json; charset=utf-8"), (header::CACHE_CONTROL, "no-store")],
            body,
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Extract the best text track (demux only, no decoding) to `cache`,
/// written via a temp file and rename so a concurrent reader never sees a
/// partial file. Files with only bitmap tracks (PGS/VobSub) have nothing
/// extractable and leave no cache file.
async fn extract_subs(state: &AppState, id: i64, path: &std::path::Path, cache: &std::path::Path) {
    let Some(ordinal) = text_sub_stream(state, id, path).await else {
        tracing::debug!("no text subtitle track in {id}");
        return;
    };
    // The file as it is before reading it: a rewrite that lands during
    // the extraction leaves a record that no longer matches.
    let stamp = media_stamp(path);
    let _permit = state.probes.acquire().await;
    let output = tokio::process::Command::new(&state.ffmpeg)
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args(["-map", &format!("0:s:{ordinal}"), "-f", "webvtt", "-"])
        .output()
        .await;
    match output {
        Ok(out) if out.status.success() && !out.stdout.is_empty() => {
            let tmp = cache.with_extension("vtt.part");
            let written = std::fs::write(&tmp, &out.stdout)
                .and_then(|_| std::fs::rename(&tmp, cache))
                .and_then(|_| std::fs::write(cache.with_extension("vtt.src"), stamp.unwrap_or_default()));
            if let Err(err) = written {
                tracing::warn!("could not write subtitle cache for {id}: {err}");
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Ok(out) => {
            tracing::debug!(
                "no extractable subtitles for {id}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(err) => {
            tracing::debug!("ffmpeg unavailable for subtitle extraction: {err}");
        }
    }
}

/// Hover/focus card on the player page. Pure CSS: no script, and
/// :focus-within means keyboard users get it too. Touch devices can't
/// hover, which is why the season/episode context is also rendered
/// inline — the card is enrichment, not the only route to the facts.
///
/// The "details" link rides at the right of the heading; the card
/// anchors to the heading itself (not the link) so it always opens
/// along the column's left edge instead of wherever the link landed.
/// The link's padding-bottom is the hover bridge: vertical padding on
/// an inline box is hit-tested but never moves the layout, so the
/// pointer can travel from the link down into the card without
/// crossing a dead zone that would dismiss it.
const PLAYER_STYLE: &str = r#"<style>
#heading { position: relative; font-size: 1.5rem; }
/* The way home, to the left of the title: normal weight, a little
   quieter than the title, in the text colour rather than a link's. */
#heading a.home { font-weight: normal; color: #aaa; margin-right: .7em; vertical-align: .05em; }
.infowrap { display: inline; font-size: 1rem; font-weight: normal;
  margin-left: 1em; padding-bottom: 1em; }
.infowrap:hover .card, .infowrap:focus-within .card { display: block; }
/* Dark surfaces (the player page, the card on either page): browser
   default link colours — navy visited links especially — vanish on
   near-black, so pin every link state to a light blue. */
body.player a:link, body.player a:visited { color: var(--accent); }
body.player a:hover, body.player a:active { color: #8fe3cb; }
/* Captions panel ("CC"): a fixed column down the right edge, the page
   re-centred in what remains. The body is centred by auto margins, so
   widening its max-width by the panel's width and handing that width
   back as right padding keeps the content box centred in the free
   region; the full-bleed video wrap does the same sum for its breakout. */
:root { --ccw: min(24rem, 40vw); }   /* rem: the panel's own font is smaller */
/* The hint line under the video: skip hint left, resume notes centred,
   CC at the right border — three equal flex sections so the centre stays
   centred whatever the other two hold (the note collapses when hidden,
   leaving the halves still aligned outward). */
p.hint { display: flex; align-items: center; gap: 1em; color: #666; font-size: .8em; }
p.hint > * { flex: 1 1 0; }
p.hint > .right { text-align: right; }
#rejoin { text-align: center; font-size: 1.15em; }
#cc { font: inherit; font-size: .75rem; font-weight: bold; letter-spacing: .06em;
  padding: .1em .5em; background: none; color: #aaa; border: 1px solid #666; border-radius: 3px;
  cursor: pointer; }
#cc[aria-pressed="true"] { background: var(--accent); color: #111; border-color: var(--accent); }
/* Lit, but the captions are in their own window: outlined, not filled. */
#cc.detached { background: none; color: var(--accent); border-color: var(--accent); border-style: dashed; }
body.cc { max-width: calc(60em + var(--ccw)); padding-right: calc(1.25rem + var(--ccw)); }
body.cc div.videowrap { width: calc(100vw - var(--ccw)); margin-left: calc(50% - 50vw + var(--ccw) / 2); }
/* Phones: no room beside the video, so the panel sits below the controls. */
@media (max-width: 40em) {
  body.cc { max-width: none; padding-right: 1rem; }
  body.cc div.videowrap { width: 100vw; margin-left: calc(50% - 50vw); }
  #cc-panel { position: static; width: auto; height: 45vh; margin-top: 1em;
    border: 1px solid #333; border-radius: 6px; }
  /* Equal thirds are too tight here: the button takes only its width,
     the hint its own, and the note gets the rest (centred within it). */
  p.hint > * { flex: 0 1 auto; }
  p.hint > #rejoin { flex: 1 1 0; }
}
</style>"#;

/// The speakers toggle in the panel's header: two silhouettes. Three
/// states, kept in data-state — "on" (lit) and "off" while the program
/// has speaker data (an .rttm sidecar, see media_db::rttm), "na" (faded,
/// struck through, disabled) while it has none. The choice is
/// remembered per browser; the panel script (CC_PANEL_SCRIPT) owns it.
const CC_SPEAKERS_BUTTON: &str = "<button type=\"button\" id=\"cc-speakers\" data-state=\"na\" \
  aria-pressed=\"false\" disabled title=\"No speaker data for this program\" \
  aria-label=\"Show speakers\">\
  <svg viewBox=\"0 0 24 16\" aria-hidden=\"true\">\
  <circle cx=\"16.5\" cy=\"4.6\" r=\"2.6\"/>\
  <path d=\"M11.6 14.2a4.9 4.9 0 0 1 9.8 0z\"/>\
  <circle cx=\"8\" cy=\"5.2\" r=\"3.2\"/>\
  <path d=\"M2 15a6 6 0 0 1 12 0z\"/>\
  <line class=\"strike\" x1=\"2.5\" y1=\"14.5\" x2=\"21.5\" y2=\"1.5\"/>\
  </svg></button>";

/// The captions panel's own styles, shared by the player page (where it
/// is a column down the right edge) and the pop-out window (where it is
/// the whole page — see CAPTIONS_STYLE).
const CC_STYLE: &str = concat!("<style>\n", r#"#cc-panel { position: fixed; top: 0; right: 0; bottom: 0; width: var(--ccw); box-sizing: border-box;
  display: flex; flex-direction: column; background: #161616; border-left: 1px solid #333;
  font-size: .85rem; }
#cc-panel[hidden] { display: none; }
#cc-panel .head { flex: none; display: flex; justify-content: space-between; align-items: center;
  gap: .5em; padding: .45em .8em; border-bottom: 1px solid #333; color: #aaa; }
#cc-panel .head .tools { display: flex; gap: .15em; flex: none; }
#cc-panel .head button { font: inherit; font-size: 1.1em; line-height: 1; padding: .1em .4em;
  background: none; color: #aaa; border: 0; border-radius: 3px; cursor: pointer; }
#cc-panel .head button:hover { background: #2a2a2a; color: #fff; }
/* Touch devices have no floating windows to pop out into. */
@media (hover: none) { #cc-pop { display: none; } }
/* The speakers toggle: lit while speakers show, plain while hidden,
   faded and struck through while the program has no speaker data. */
#cc-speakers svg { width: 1.5em; height: 1em; vertical-align: -.12em; fill: currentColor; overflow: visible; }
#cc-speakers .strike { display: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; }
#cc-panel .head #cc-speakers[data-state="on"] { color: var(--accent); }
#cc-panel .head #cc-speakers[data-state="na"] { opacity: .35; cursor: default; }
#cc-panel .head #cc-speakers[data-state="na"]:hover { background: none; color: #aaa; }
#cc-speakers[data-state="na"] .strike { display: block; }
#cc-track.nospeakers a.cue .who { display: none; }
#cc-track.nospeakers a.cue.voiced { box-shadow: none; }
#cc-body { position: relative; flex: 1; min-height: 0; display: flex; flex-direction: column; }
#cc-list { position: relative; flex: 1; min-height: 0; overflow-y: auto; overscroll-behavior: contain; }
/* The way back to now, while the viewer has scrolled off elsewhere:
   pinned over the list's top or bottom edge, pulsing. */
.cc-arrow { position: absolute; left: 50%; transform: translateX(-50%); z-index: 5;
  padding: .25em .9em; border: 0; border-radius: 1em; background: var(--accent); color: #111;
  font: inherit; font-weight: bold; cursor: pointer; box-shadow: 0 2px 8px rgba(0,0,0,.5); }
.cc-arrow[hidden] { display: none; }
#cc-up { top: .5em; }
#cc-down { bottom: .5em; }
/* flow-root: the first line's top margin (its lead-in gap) must not
   collapse through the track, which anchors the playhead and the rule. */
#cc-track { position: relative; display: flow-root; margin: .4em 0; }
/* The timeline: a rule that runs on through the gaps, so a stretch with
   nothing said still reads as time passing. */
#cc-track::before { content: ""; position: absolute; top: 0; bottom: 0; left: 4em;
  border-left: 1px solid #2c2c2c; }
#cc-track a.cue { position: relative; display: flex; gap: .7em; padding: .12em .8em .12em .6em;
  line-height: 1.35; text-decoration: none; }
#cc-track a.cue, #cc-track a.cue:link, #cc-track a.cue:visited { color: #c8c8c8; }
#cc-track a.cue:hover { background: #222; color: #fff; }
#cc-track a.cue.on { background: #26313f; color: #fff; }
#cc-track a.cue time { flex: none; width: 3.4em; text-align: right; color: #777;
  font-size: .9em; font-variant-numeric: tabular-nums; }
#cc-track a.cue.on time { color: var(--accent); }
/* A line with a known speaker (an .rttm sidecar): the speaker's colour
   as a bar along the timeline and the name, in that colour, before the
   text. */
#cc-track a.cue.voiced { box-shadow: inset 3px 0 0 var(--who); }
#cc-track a.cue .who { color: var(--who); font-weight: 600; font-size: .85em; margin-right: .5em; }
#cc-now { position: absolute; left: 0; right: 0; height: 2px; background: var(--accent); opacity: .6;
  pointer-events: none; }
#cc-panel .empty { padding: 1em .9em; color: #888; }
"#, "</style>");

/// The pop-out captions window: the panel is the page.
const CAPTIONS_STYLE: &str = r#"<style>
body.captions { max-width: none; margin: 0; padding: 0; background: #161616; color: #ddd; overflow: hidden; }
body.captions #cc-panel { position: fixed; top: 0; left: 0; right: 0; bottom: 0; width: auto; border: 0;
  font-size: .95rem; }
body.captions #cc-panel .head { color: #ddd; }
body.captions #cc-panel .head #cc-title { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
#cc-dock { font-size: .8em !important; border: 1px solid #555 !important; }
</style>"#;

/// The captions panel, shared by the player page and the pop-out window:
/// a program's cues down a column, placed along the running time (a line
/// sits at its start time on a pixels-per-second scale, pushed down only
/// as far as the line above needs, so silence is blank space and quick
/// exchanges pack solid), with a playhead bar, the current line
/// highlighted, the list following playback unless the viewer just
/// scrolled it, and a click seeking. The host supplies the clock
/// (opts.time, opts.duration), the seek (opts.seek) and a line's link
/// target (opts.href), and calls follow() as the clock moves.
const CC_PANEL_SCRIPT: &str = r#"<script>
window.ccPanel = function (list, track, opts) {
  var cues = [], cueEls = [], tops = [], bottoms = [], now = null, active = -1;
  var HOLD = 20000;    // ms the list stays where the viewer scrolled it before following again
  var userUntil = 0;   // the viewer scrolled the list: no following until then
  // The way back while the viewer reads elsewhere: an arrow pinned over
  // the list's top or bottom edge (whichever side now is on) carrying
  // the current time, pulsing slowly at first and quickening as the hold
  // runs out and the list is about to jump back; a click goes at once.
  var body = document.createElement('div');
  body.id = 'cc-body';
  list.parentNode.insertBefore(body, list);
  body.appendChild(list);
  function arrow(id, glyph) {
    var b = document.createElement('button');
    b.type = 'button'; b.id = id; b.className = 'cc-arrow'; b.hidden = true; b.dataset.glyph = glyph;
    b.addEventListener('click', function () { userUntil = 0; follow(true); });
    body.appendChild(b);
    return b;
  }
  var up = arrow('cc-up', '▲'), down = arrow('cc-down', '▼');
  var pulse = null, phase = 0, lastBeat = 0;
  function beat() {
    var t = Date.now();
    var remaining = Math.max(0, userUntil - t);
    var period = 150 + 1050 * Math.min(1, remaining / HOLD);   // 1.2 s at rest, 150 ms at the end
    phase += (t - lastBeat) / period;
    lastBeat = t;
    // A gentle swell, not a flash: the arrow stays readable throughout and
    // moves through a third of the range it could.
    var o = 0.77 + 0.23 * (0.5 + 0.5 * Math.sin(2 * Math.PI * phase));
    (up.hidden ? down : up).style.opacity = o;
  }
  function stopPulse() {
    if (pulse) { clearInterval(pulse); pulse = null; }
    up.style.opacity = ''; down.style.opacity = '';
  }
  function hideArrows() { up.hidden = true; down.hidden = true; stopPulse(); }
  function arrows() {
    if (!cues.length || !now || !visible() || Date.now() >= userUntil) { hideArrows(); return; }
    var t = opts.time() || 0;
    var pos = y(t, index(t)) + track.offsetTop;
    var top = list.scrollTop, h = list.clientHeight;
    var which = pos < top ? up : pos > top + h ? down : null;
    up.hidden = which !== up;
    down.hidden = which !== down;
    if (!which) { stopPulse(); return; }
    which.textContent = which.dataset.glyph + ' ' + mmss(t);
    if (!pulse) { lastBeat = Date.now(); pulse = setInterval(beat, 40); }
  }
  list.addEventListener('scroll', function () { arrows(); }, { passive: true });
  function mmss(t) {
    var m = Math.floor(t / 60), s = Math.floor(t % 60);
    return m + ':' + (s < 10 ? '0' : '') + s;
  }
  function visible() { return list.clientHeight > 0; }
  // Speakers (an .rttm sidecar): shown or not, the viewer's choice,
  // remembered per browser; the header button reflects it, or reads as
  // not applicable while the program has no speaker data.
  var speakersBtn = document.getElementById('cc-speakers');
  var wantSpeakers = true;
  try { wantSpeakers = localStorage.getItem('cc-speakers') !== '0'; } catch (e) {}
  function haveSpeakers() {
    for (var i = 0; i < cues.length; i++) if (cues[i].speaker) return true;
    return false;
  }
  function speakersUi() {
    var have = haveSpeakers(), on = have && wantSpeakers;
    track.classList.toggle('nospeakers', !on);
    if (!speakersBtn) return;
    speakersBtn.dataset.state = !have ? 'na' : on ? 'on' : 'off';
    speakersBtn.disabled = !have;
    speakersBtn.setAttribute('aria-pressed', on ? 'true' : 'false');
    speakersBtn.title = !have ? 'No speaker data for this program'
      : on ? 'Speakers shown — click to hide them' : 'Speakers hidden — click to show them';
  }
  if (speakersBtn) speakersBtn.addEventListener('click', function () {
    if (!haveSpeakers()) return;
    wantSpeakers = !wantSpeakers;
    try { localStorage.setItem('cc-speakers', wantSpeakers ? '1' : '0'); } catch (e) {}
    speakersUi(); layout(); follow(true);
  });
  function empty(text) {
    cues = []; cueEls = []; tops = []; bottoms = []; now = null; active = -1;
    track.innerHTML = '';
    var d = document.createElement('div');
    d.className = 'empty'; d.textContent = text;
    track.appendChild(d);
    speakersUi();
  }
  // A speaker's colour: a distinguishable palette handed out in order of
  // first appearance, so the leads get the clearest hues; past the
  // palette's end the wheel is walked in a golden-angle stride.
  var PALETTE = ['#7fb8ff', '#ffb070', '#8fe08f', '#f090e0', '#ffe070', '#70e0e0', '#c8a0ff', '#ff9090'];
  var speakers = {};
  function colour(who) {
    if (!(who in speakers)) {
      var n = Object.keys(speakers).length;
      speakers[who] = n < PALETTE.length ? PALETTE[n] : 'hsl(' + ((n * 137.5) % 360) + ', 70%, 72%)';
    }
    return speakers[who];
  }
  function render(newCues) {
    cues = newCues; cueEls = []; active = -1; speakers = {};
    var frag = document.createDocumentFragment();
    for (var i = 0; i < cues.length; i++) {
      var a = document.createElement('a');
      a.className = 'cue';
      a.href = opts.href ? opts.href(cues[i].start) : '#';
      a.dataset.i = i;
      var t = document.createElement('time');
      t.textContent = mmss(cues[i].start);
      var s = document.createElement('span');
      if (cues[i].speaker) {
        a.classList.add('voiced');
        a.style.setProperty('--who', colour(cues[i].speaker));
        var who = document.createElement('b');
        who.className = 'who'; who.textContent = cues[i].speaker;
        s.appendChild(who);
      }
      s.appendChild(document.createTextNode(cues[i].text));
      a.appendChild(t); a.appendChild(s);
      frag.appendChild(a);
      cueEls.push(a);
    }
    now = document.createElement('div');
    now.id = 'cc-now';
    frag.appendChild(now);
    track.innerHTML = '';
    track.appendChild(frag);
    speakersUi();
    layout();
    follow(true);
  }
  // Each line goes at its start time × scale, or straight under the line
  // above when that would overlap. The scale is the program's own: the
  // median of (line height ÷ seconds to the next line), so a typical pair
  // of lines just touches. All writes, then all reads, then all writes:
  // interleaving them would force a reflow per line.
  function layout() {
    var n = cueEls.length;
    if (!n) return;
    var i, heights = [];
    for (i = 0; i < n; i++) cueEls[i].style.marginTop = '0';
    for (i = 0; i < n; i++) heights.push(cueEls[i].offsetHeight);
    var ratios = [];
    for (i = 1; i < n; i++) {
      var gap = cues[i].start - cues[i - 1].start;
      if (gap > 0.2) ratios.push(heights[i - 1] / gap);
    }
    ratios.sort(function (a, b) { return a - b; });
    var scale = ratios.length ? ratios[ratios.length >> 1] : 6;
    scale = Math.max(1, Math.min(12, scale));
    var bottom = 0;
    for (i = 0; i < n; i++) {
      var top = Math.max(cues[i].start * scale, bottom);
      cueEls[i].style.marginTop = Math.round((top - bottom) * 10) / 10 + 'px';
      bottom = top + heights[i];
    }
    var d = opts.duration();
    var end = isFinite(d) && d > 0 ? d : cues[n - 1].end;
    track.style.minHeight = (Math.max(bottom, end * scale) + 24) + 'px';
    tops = []; bottoms = [];
    for (i = 0; i < n; i++) {
      tops.push(cueEls[i].offsetTop);
      bottoms.push(cueEls[i].offsetTop + heights[i]);
    }
  }
  function index(t) {
    var lo = 0, hi = cues.length - 1, i = -1;
    while (lo <= hi) {
      var mid = (lo + hi) >> 1;
      if (cues[mid].start <= t) { i = mid; lo = mid + 1; } else hi = mid - 1;
    }
    return i;
  }
  // The playhead's place in the column: part-way down the current line,
  // or proportionally through the gap to the next one.
  function y(t, i) {
    if (i < 0) return cues[0].start > 0 ? Math.min(1, t / cues[0].start) * tops[0] : 0;
    var c = cues[i];
    if (t < c.end) return tops[i] + Math.min(1, (t - c.start) / Math.max(0.1, c.end - c.start)) * (bottoms[i] - tops[i]);
    var from = c.end, y0 = bottoms[i], to, y1;
    if (i + 1 < cues.length) { to = cues[i + 1].start; y1 = tops[i + 1]; }
    else { var d = opts.duration(); to = isFinite(d) ? d : from; y1 = track.offsetHeight; }
    if (to <= from) return y0;
    return y0 + Math.min(1, (t - from) / (to - from)) * (y1 - y0);
  }
  function follow(force) {
    if (!cues.length || !now || !visible()) return;
    var t = opts.time() || 0;
    var i = index(t);
    var yy = y(t, i);
    now.style.top = yy + 'px';
    var cur = i >= 0 && t < cues[i].end ? i : -1;
    if (cur !== active) {
      if (active >= 0) cueEls[active].classList.remove('on');
      if (cur >= 0) cueEls[cur].classList.add('on');
      active = cur;
    }
    if (!force && Date.now() < userUntil) { arrows(); return; }
    hideArrows();
    var top = list.scrollTop, h = list.clientHeight;
    var pos = yy + track.offsetTop;
    if (!force && pos >= top + h * 0.15 && pos <= top + h * 0.7) return;
    var target = Math.max(0, pos - h * 0.3);
    var smooth = !force && Math.abs(target - top) < 3 * h;
    try { list.scrollTo({ top: target, behavior: smooth ? 'smooth' : 'auto' }); }
    catch (e) { list.scrollTop = target; }
  }
  ['wheel', 'touchmove', 'mousedown', 'keydown'].forEach(function (ev) {
    list.addEventListener(ev, function () { userUntil = Date.now() + HOLD; }, { passive: true });
  });
  // Click a line: seek there (modifier clicks keep the link's own meaning).
  track.addEventListener('click', function (e) {
    var a = e.target && e.target.closest ? e.target.closest('a.cue') : null;
    if (!a || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    var c = cues[+a.dataset.i];
    if (!c) return;
    userUntil = 0;
    opts.seek(c.start);
    follow(true);
  });
  var resizeTimer = null;
  addEventListener('resize', function () {
    if (!cues.length || !visible()) return;
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(function () { if (visible()) { layout(); follow(true); } }, 150);
  });
  return { setCues: render, empty: empty, follow: follow, layout: layout,
           hasCues: function () { return cues.length > 0; } };
};
</script>"#;

/// The pop-out window's script: it shows one program's captions (fetched
/// as the same WebVTT the player uses) and follows the player tab that
/// opened it over a BroadcastChannel, by session id — position and
/// program in, seeks out. When the player moves to the next episode, the
/// window loads that one's captions. "Dock" asks the player to show its
/// own panel again and closes the window.
const CAPTIONS_SCRIPT: &str = r#"<script>
(function () {
  var list = document.getElementById('cc-list'), track = document.getElementById('cc-track');
  var titleEl = document.getElementById('cc-title');
  var session = new URLSearchParams(location.search).get('s') || '';
  var id = location.pathname.replace(/.*\//, '');
  var state = { t: 0, duration: NaN };
  var bc = null;
  try { bc = new BroadcastChannel('mediaserver-player'); } catch (e) {}
  function post(m) { if (bc) { m.s = session; bc.postMessage(m); } }
  var panel = ccPanel(list, track, {
    time: function () { return state.t; },
    duration: function () { return state.duration; },
    href: function (t) { return '/play/' + id + '#' + Math.floor(t) + 's'; },
    seek: function (t) { state.t = t; post({ type: 'seek', t: t }); }
  });
  // WebVTT to cues: blocks with a timing line; tags and ASS-style
  // positioning stripped, entities decoded, whitespace folded.
  function decode(s) { var ta = document.createElement('textarea'); ta.innerHTML = s; return ta.value; }
  function ts(s) {
    var p = s.trim().split(' ')[0].split(':');
    var sec = parseFloat(p.pop()), m = parseInt(p.pop() || '0', 10), h = parseInt(p.pop() || '0', 10);
    return h * 3600 + m * 60 + sec;
  }
  function parseVtt(text) {
    var out = [], blocks = text.replace(/\r/g, '').split(/\n\n+/);
    for (var i = 0; i < blocks.length; i++) {
      var lines = blocks[i].split('\n'), ti = -1;
      for (var j = 0; j < lines.length; j++) if (lines[j].indexOf('-->') >= 0) { ti = j; break; }
      if (ti < 0) continue;
      var times = lines[ti].split('-->');
      var start = ts(times[0]), end = ts(times[1] || '');
      if (isNaN(start) || isNaN(end)) continue;
      var raw = lines.slice(ti + 1).join(' ');
      var clean = function (t) { return decode(t.replace(/<[^>]*>/g, '').replace(/\{\\[^}]*\}/g, '')).replace(/\s+/g, ' ').trim(); };
      // Voice spans, <v Name>: two or more in one cue (a dashed exchange)
      // become a line each; otherwise the cue is one line, named or not.
      var re = /<v(?:\.[^ >]*)? ([^>]*)>([\s\S]*?)(?:<\/v>|$)/g, m, voiced = [];
      while ((m = re.exec(raw))) voiced.push({ text: clean(m[2]), speaker: decode(m[1]).trim() });
      var parts = voiced.length > 1 ? voiced : [{ text: clean(raw), speaker: voiced.length ? voiced[0].speaker : '' }];
      for (var k = 0; k < parts.length; k++) {
        if (parts[k].text) out.push({ start: start, end: end, text: parts[k].text, speaker: parts[k].speaker });
      }
    }
    out.sort(function (a, b) { return a.start - b.start; });
    return out;
  }
  function load(newId) {
    id = newId;
    panel.empty('Loading captions…');
    fetch('/subs/' + newId + '.vtt').then(function (r) {
      if (!r.ok) throw 0;
      return r.text();
    }).then(function (text) {
      if (id !== newId) return;
      var cues = parseVtt(text);
      if (cues.length) panel.setCues(cues); else panel.empty('No captions for this program.');
    }).catch(function () {
      if (id === newId) panel.empty('No captions for this program.');
    });
  }
  if (bc) {
    var goneTimer = null;
    bc.onmessage = function (e) {
      var m = e.data;
      if (!m || m.s !== session) return;
      if (m.type === 'gone') {
        // The player page is going away. A reload or a move to another
        // program brings a player back within the grace period (its
        // ping or state cancels this); otherwise this window is orphaned.
        clearTimeout(goneTimer);
        goneTimer = setTimeout(function () { window.close(); }, 4000);
        return;
      }
      clearTimeout(goneTimer);
      if (m.type === 'ping') { post({ type: 'pong' }); return; }   // the player asks if we are still here
      if (m.type === 'close') { window.close(); return; }
      if (m.type !== 'state') return;
      if (m.title && titleEl.textContent !== m.title) {
        titleEl.textContent = m.title;
        document.title = 'Captions — ' + m.title;
      }
      state.t = m.t; state.duration = m.duration;
      if (m.id && m.id !== id) load(m.id);
      panel.follow(false);
    };
  } else {
    titleEl.textContent = 'This browser cannot follow the player from a second window.';
  }
  document.getElementById('cc-dock').addEventListener('click', function () {
    post({ type: 'dock' });
    window.close();
  });
  // Closed by any route (dock, the player's request, the window's own
  // close box): the player unlights its button.
  addEventListener('pagehide', function () { post({ type: 'bye' }); });
  load(id);
  post({ type: 'hello' });   // a paused player answers with its state
})();
</script>"#;

/// The details cards on listings: an element marked data-card shows its
/// card, fetched from /card/{id} the first time and kept, when the
/// pointer has rested on it for a moment or the keyboard reaches it.
/// Beside a poster (left of it near the right edge), under a row (above
/// it near the bottom); always inside the window, over the page rather
/// than in it, so a card neither lengthens the page nor is cut off by a
/// strip that scrolls. Touch screens have no hover and get no cards: a
/// tap goes to the item, whose page says it all.
const CARDS_SCRIPT: &str = r#"<script>
(function () {
  if (matchMedia('(hover: none)').matches) return;
  var timer = null, current = null;
  function target(node) { return node && node.closest ? node.closest('[data-card]') : null; }
  function place(el, card) {
    var r = el.getBoundingClientRect(), x, y;
    card.style.display = 'block';
    var w = card.offsetWidth, h = card.offsetHeight;
    card.style.display = '';
    if (el.classList.contains('row')) {
      x = r.left + 32;
      y = r.bottom + h + 12 > innerHeight && r.top - h > 12 ? r.top - h - 4 : r.bottom + 4;
    } else {
      x = r.right + 10;
      if (x + w > innerWidth - 8) x = r.left - w - 10;
      y = r.top;
    }
    card.style.left = Math.max(8, Math.min(x, innerWidth - w - 8)) + 'px';
    card.style.top = Math.max(8, Math.min(y, innerHeight - h - 8)) + 'px';
  }
  function show(el) {
    var card = el.querySelector('.card');
    if (!card) return;
    el.classList.add('show');
    if (card.dataset.state === 'loaded') { place(el, card); return; }
    if (card.dataset.state) return;
    card.dataset.state = 'loading';
    fetch('/card/' + el.dataset.card).then(function (r) {
      if (!r.ok) throw 0;
      return r.text();
    }).then(function (html) {
      card.innerHTML = html;
      card.dataset.state = 'loaded';
      card.classList.add('loaded');
      place(el, card);
    }).catch(function () { delete card.dataset.state; });
  }
  function leave() {
    clearTimeout(timer);
    if (current) current.classList.remove('show');
    current = null;
  }
  // One card at a time. Only a pointer that moved counts: a page that
  // scrolls under a resting pointer reports what comes to lie under it
  // as a hover too, which must not take over from the keyboard.
  var lastX = -1, lastY = -1;
  document.addEventListener('mouseover', function (e) {
    if (e.clientX === lastX && e.clientY === lastY) return;
    lastX = e.clientX; lastY = e.clientY;
    var el = target(e.target);
    if (el === current) return;
    leave();
    if (!el) return;
    current = el;
    timer = setTimeout(function () { show(el); }, 500);
  });
  document.documentElement.addEventListener('mouseleave', leave);
  document.addEventListener('focusin', function (e) {
    if (!e.target.matches || !e.target.matches(':focus-visible')) return;
    var el = target(e.target);
    if (el === current) return;
    leave();
    if (el) { current = el; show(el); }
  });
  // The card stays put while the page moves, so it goes, unless the
  // keyboard is what brought it: then it follows its item.
  addEventListener('scroll', function () {
    if (!current) return;
    var card = current.querySelector('.card.loaded');
    if (current.querySelector(':focus-visible')) { if (card) place(current, card); }
    else leave();
  }, true);
})();
</script>"#;

/// The player's script: resume (the playback position rides in the URL
/// fragment, so a paused or scrubbed player yields a bookmarkable link
/// that picks up where it left off — fragments never reach the server, so
/// this is client side; the position is also stashed in sessionStorage
/// per file, backing a 30-second "resume at m:ss" offer for viewers who
/// come back via links instead of Back), ← / → skipping 10 seconds and space toggling
/// play/pause wherever focus is, asynchronous subtitle
/// extraction, the captions panel (every subtitle line down a column at the
/// right, laid out along the running time, click to seek — see the CC block
/// inside), and auto-play of the next episode. That last one swaps the
/// next episode's page pieces into this one instead of navigating: the
/// <video> element survives, so a fullscreen player stays fullscreen, and
/// pushState keeps the URL truthful for reload/bookmark/resume. The same
/// script serves the music detail page, whose <audio> is the player: it
/// fetches the page at the same path prefix (/play/ or /item/) and
/// replaces every element marked data-swap, and links carrying
/// data-swap-id (prior/next/next-up) swap instead of navigating.
const PLAYER_SCRIPT: &str = r#"<script>
(function () {
  var v = document.getElementById('player');
  if (!v) return;
  // timeupdate fires ~4x/second; flooring to whole seconds throttles the
  // stamping to once per second, which also keeps us far below browsers'
  // history-API rate limits. replaceState mutates the current session
  // entry rather than adding one, so history never grows.
  var last = -1;
  var honoured = true;   // false while an incoming #position is pending
  function stamp() {
    if (!honoured) return;   // never overwrite a URL we have not acted on yet
    var t = Math.floor(v.currentTime || 0);
    if (t === last) return;
    last = t;
    if (!rejoinHold) savePos(v.dataset.id, t);
    history.replaceState(null, '', location.pathname + (t > 0 ? '#' + t + 's' : ''));
  }
  v.addEventListener('timeupdate', stamp);
  v.addEventListener('pause', stamp);
  v.addEventListener('seeked', stamp);
  // Fullscreen is taken by the wrapper around the video, not the video
  // itself: a fullscreen <video> is drawn alone, so the skip-intro
  // button would vanish. The native controls' own fullscreen button is
  // hidden (controlslist / the WebKit pseudo-element) in favour of the
  // page's (#fs), a double-click on the video and the 'f' key, all of
  // which take the wrapper — with the same native controls inside.
  // Where a native button survives (Firefox), its video-only fullscreen
  // is retargeted to the wrapper if the browser allows the second
  // request; Chrome spends the gesture on the first, hence the hiding.
  // Prefixed forms for Safari, which has no unprefixed element
  // fullscreen; on iPhones video fullscreen is the system's own and
  // nothing overlays it.
  var wrap = v.parentElement;
  function fullscreenEl() { return document.fullscreenElement || document.webkitFullscreenElement || null; }
  function swallow(p) { if (p && p.catch) p.catch(function () {}); }
  function enterFullscreen() {
    if (!wrap) return;
    var f = wrap.requestFullscreen || wrap.webkitRequestFullscreen;
    if (f) { try { swallow(f.call(wrap)); } catch (e) {} }
  }
  function exitFullscreen() {
    var f = document.exitFullscreen || document.webkitExitFullscreen;
    if (f) { try { swallow(f.call(document)); } catch (e) {} }
  }
  function retarget() {
    if (fullscreenEl() !== v || !wrap) return;
    var f = document.exitFullscreen || document.webkitExitFullscreen;
    var p = null;
    try { p = f.call(document); } catch (e) {}
    if (p && p.then) p.then(enterFullscreen, function () {}); else enterFullscreen();
  }
  document.addEventListener('fullscreenchange', retarget);
  document.addEventListener('webkitfullscreenchange', retarget);
  function toggleFullscreen() { if (fullscreenEl()) exitFullscreen(); else enterFullscreen(); }
  var fsBtn = document.getElementById('fs');
  if (fsBtn) fsBtn.addEventListener('click', toggleFullscreen);
  // The button shows while the viewer is doing something — the pointer
  // moving over the video, a tap on it, a key — and fades a few seconds
  // after, the way the native controls do; while paused it stays. A
  // faded button is also inert, so a tap where it was reaches the
  // video's own controls instead.
  var activeTimer = null;
  function setActive(on) {
    if (!wrap) return;
    wrap.classList.toggle('active', on);
    if (activeTimer) { clearTimeout(activeTimer); activeTimer = null; }
    if (on && !v.paused) activeTimer = setTimeout(function () { setActive(false); }, 3000);
  }
  function poke() { setActive(true); }
  if (wrap) {
    // Capture phase: the video's own controls stop these bubbling.
    wrap.addEventListener('pointermove', poke, true);
    wrap.addEventListener('pointerdown', poke, true);
    wrap.addEventListener('touchstart', poke, { capture: true, passive: true });
    // A mouse leaving the video takes the button with it; a finger
    // lifting off "leaves" too, and must not (the fade timer handles it).
    wrap.addEventListener('pointerleave', function (e) {
      if (e.pointerType === 'mouse' && !v.paused) setActive(false);
    });
  }
  document.addEventListener('keydown', poke);
  v.addEventListener('pause', function () { setActive(true); });
  v.addEventListener('play', function () { setActive(true); });
  v.addEventListener('dblclick', function (e) { e.preventDefault(); toggleFullscreen(); });
  function fsSync() {
    var on = fullscreenEl() === wrap;
    if (fsBtn) { fsBtn.title = on ? 'Leave fullscreen (f)' : 'Fullscreen (f)'; fsBtn.setAttribute('aria-label', on ? 'Leave fullscreen' : 'Fullscreen'); }
  }
  document.addEventListener('fullscreenchange', fsSync);
  document.addEventListener('webkitfullscreenchange', fsSync);
  // Arrow keys skip 10 s and space toggles play/pause, wherever focus
  // is. Registered on the capture phase and stopping propagation so the
  // native controls (which seek by their own step and toggle on space
  // when the <video> is focused) never see the key — otherwise the two
  // actions would stack. Modified keys and text fields are left alone,
  // and so is space on a focused button: that is how a button is pressed.
  function ownsKey(e) {
    if (e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return false;
    var t = e.target, tag = t && t.tagName;
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (t && t.isContentEditable)) return false;
    var space = e.key === ' ' || e.key === 'Spacebar';
    if (space && tag === 'BUTTON') return false;
    return space || e.key === 'ArrowLeft' || e.key === 'ArrowRight' || e.key === 'f' || e.key === 'F';
  }
  document.addEventListener('keydown', function (e) {
    if (!ownsKey(e)) return;
    e.preventDefault();
    e.stopPropagation();
    if (e.key === ' ' || e.key === 'Spacebar') {
      if (e.repeat) return;   // a held key is one press, not a flicker
      if (v.paused) {
        var p = v.play();
        if (p && p.catch) p.catch(function () {});
      } else {
        v.pause();
      }
      return;
    }
    if (e.key === 'f' || e.key === 'F') {
      if (e.repeat) return;
      toggleFullscreen();
      return;
    }
    var step = e.key === 'ArrowLeft' ? -10 : 10;
    var end = isFinite(v.duration) ? v.duration : Infinity;
    try { v.currentTime = Math.max(0, Math.min(end, (v.currentTime || 0) + step)); } catch (err) {}
  }, true);
  // The keyup as well: a button presses on space's keyup, and the native
  // controls' play button is one.
  document.addEventListener('keyup', function (e) {
    if (ownsKey(e)) { e.preventDefault(); e.stopPropagation(); }
  }, true);

  // Subtitles that need extracting (#subs carries the file id) are fetched
  // while the video already plays and attached when ready.
  function attachSubs() {
    var note = document.getElementById('subs');
    if (!note || !note.dataset.extract) return;
    var id = note.dataset.extract;
    fetch('/subs/' + id + '.vtt').then(function (r) {
      if (!r.ok) throw 0;
      return r.blob();
    }).then(function (b) {
      if (v.dataset.id !== id) return;   // moved on to another episode meanwhile
      var t = document.createElement('track');
      t.kind = 'subtitles'; t.label = 'Subtitles'; t.srclang = 'en';
      t.src = URL.createObjectURL(b); t.default = true;
      v.appendChild(t); t.track.mode = 'showing';
      note.textContent = 'Subtitles ready.';
      ccRefresh();   // the captions panel can fill in now
    }).catch(function () {
      if (v.dataset.id === id) note.textContent = 'Subtitles could not be extracted.';
    });
  }
  attachSubs();

  // Second, ephemeral resume path: the URL fragment is lost when the
  // viewer wanders off through links and returns some other way than
  // Back, so the position is also stashed in sessionStorage per file id.
  // A stored position surfaces as a "resume at m:ss" link beside the
  // skip hint for 30 seconds; while the offer stands, stamping leaves
  // the stored position alone so playback from 0:00 cannot clobber it,
  // and clicking seeks there. sessionStorage can be walled off (private
  // windows): every access is guarded and the feature sits out.
  function loadPos(id) {
    try { return parseFloat(sessionStorage.getItem('playpos:' + id)) || 0; } catch (e) { return 0; }
  }
  function savePos(id, t) {
    try {
      if (t > 0) sessionStorage.setItem('playpos:' + id, String(t));
      else sessionStorage.removeItem('playpos:' + id);
    } catch (e) {}
  }
  function mmss(t) {
    var m = Math.floor(t / 60), s = Math.floor(t % 60);
    return m + ':' + (s < 10 ? '0' : '') + s;
  }
  // The video page hosts both resume notes in the #rejoin slot beside the
  // skip hint; the music page has only its #resume line below the player.
  var rejoin = document.getElementById('rejoin') || document.getElementById('resume');
  var rejoinTimer = null, rejoinHold = false;
  function dropRejoin() {
    if (rejoinTimer) { clearTimeout(rejoinTimer); rejoinTimer = null; }
    rejoinHold = false;
    if (rejoin) { rejoin.hidden = true; rejoin.textContent = ''; }
  }
  function offerRejoin() {
    dropRejoin();
    if (!rejoin) return;
    var t = loadPos(v.dataset.id);
    if (!(t > 9)) return;   // trivial positions are not worth an offer
    var id = v.dataset.id;
    var a = document.createElement('a');
    a.href = location.pathname + '#' + Math.floor(t) + 's';
    a.textContent = 'resume at ' + mmss(t);
    a.addEventListener('click', function (e) {
      e.preventDefault();
      dropRejoin();
      // Metadata may still be loading; seeking before it throws away the
      // position, so defer like the fragment path (id-checked: the page
      // may have swapped to another episode by then).
      var seekBack = function () {
        if (v.dataset.id === id) { try { v.currentTime = t; } catch (err) {} }
      };
      if (v.readyState >= 1) seekBack();
      else v.addEventListener('loadedmetadata', seekBack, { once: true });
      var p = v.play();
      if (p && p.catch) p.catch(function () {});
    });
    rejoin.appendChild(a);
    rejoin.hidden = false;
    rejoinHold = true;
    rejoinTimer = setTimeout(dropRejoin, 30000);
  }
  // "Resuming at m:ss — start from the beginning", 30 seconds in the
  // rejoin slot. No hold: this resume is already in motion.
  function showResuming(t) {
    if (!rejoin) return;
    dropRejoin();
    rejoin.innerHTML = 'Resuming at ' + mmss(t) +
      ' — <a href="' + location.pathname + '">start from the beginning</a>';
    rejoin.hidden = false;
    rejoinTimer = setTimeout(dropRejoin, 30000);
  }
  // With a profile chosen (data-track), the server keeps the position
  // too: told on the way out of a program — leaving the page, the tab
  // going hidden (the phone case, where pagehide is unreliable), moving
  // to another episode — once a minute meanwhile, and when one plays to
  // its end. A beacon, so the send survives the page's unload.
  function report(ev) {
    if (!v.dataset.track || !v.dataset.id) return;
    var body = JSON.stringify({ id: parseInt(v.dataset.id, 10), event: ev,
      position: v.currentTime || 0, duration: isFinite(v.duration) ? v.duration : null });
    try { navigator.sendBeacon('/api/watch', new Blob([body], { type: 'application/json' })); } catch (e) {}
  }
  // Catch positions the 1-second stamping missed on the way out, and
  // remember whether playback was running for the pageshow handler.
  var wasPlaying = false;
  addEventListener('pagehide', function () {
    wasPlaying = !v.paused && !v.ended;
    if (!rejoinHold && honoured) savePos(v.dataset.id, Math.floor(v.currentTime || 0));
    if (!v.ended) report('leave');
  });
  document.addEventListener('visibilitychange', function () {
    if (document.visibilityState === 'hidden' && !v.ended) report('leave');
  });
  // And once a minute while playing, so a browser killed outright (or a
  // laptop shut) loses at most a minute. Timed from the clock, not
  // timeupdate ticks, and only while playback is actually running.
  var lastReport = Date.now();
  v.addEventListener('timeupdate', function () {
    if (v.paused || v.ended || Date.now() - lastReport < 60000) return;
    lastReport = Date.now();
    report('tick');
  });
  v.addEventListener('play', function () { lastReport = Date.now(); });
  // Back to a page the browser kept in its back/forward cache: nothing
  // re-runs and media is paused on entry, so the video sits silent at the
  // right position with no note. Restore what a fresh fragment load would
  // have done: the resuming note, and playback if it was running.
  addEventListener('pageshow', function (e) {
    if (!e.persisted) return;
    var t = Math.floor(v.currentTime || 0);
    if (t > 0) showResuming(t);
    if (wasPlaying) {
      var p = v.play();
      if (p && p.catch) p.catch(function () {});
    }
  });

  // Skip intro / credits: segments the catalog knows (named chapter
  // markers or .edl sidecars) surface as a button over the player while
  // playback is inside one — a nudge, never an auto-skip. A credits
  // segment usually reaches the end of the file, so skipping it fires
  // 'ended' and the auto-play-next machinery takes over from there.
  var skipBtn = document.getElementById('skipseg');
  var segs = [];
  function loadSegs() {
    try { segs = JSON.parse(v.dataset.segments || '[]'); } catch (e) { segs = []; }
  }
  loadSegs();
  var SEG_LABELS = { intro: 'Skip intro', credits: 'Skip credits', recap: 'Skip recap' };
  function activeSeg() {
    var t = v.currentTime || 0;
    for (var i = 0; i < segs.length; i++) {
      if (t >= segs[i].start && t < segs[i].end - 0.5) return segs[i];
    }
    return null;
  }
  if (skipBtn) {
    v.addEventListener('timeupdate', function () {
      var s = activeSeg();
      if (!s) { skipBtn.hidden = true; return; }
      skipBtn.textContent = SEG_LABELS[s.kind] || 'Skip';
      skipBtn.hidden = false;
    });
    skipBtn.addEventListener('click', function () {
      var s = activeSeg();
      if (!s) return;
      var end = isFinite(v.duration) ? v.duration : s.end;
      try { v.currentTime = Math.min(s.end, end); } catch (e) {}
      skipBtn.hidden = true;
    });
  }

  // Auto-play next: remembered per browser, on unless switched off.
  var box = document.getElementById('autonext');
  if (box) {
    try { box.checked = localStorage.getItem('autonext') !== '0'; } catch (e) {}
    box.addEventListener('change', function () {
      try { localStorage.setItem('autonext', box.checked ? '1' : '0'); } catch (e) {}
    });
  }
  // Captions panel ("CC" at the right end of the hint line): every line
  // of the subtitle track down a column at the right edge, laid out along
  // the running time by the shared panel code (CC_PANEL_SCRIPT — the
  // pop-out window uses it too). This side reads the cues from the
  // <track> the browser already parsed — the .srt sidecar as WebVTT, or
  // the extracted embedded track — so nothing is fetched twice; keeps
  // the page layout and the button in step; and talks to a popped-out
  // captions window over a BroadcastChannel keyed by a per-tab session
  // (position and program out, seeks in). Remembered per browser like
  // auto-play; shown only while the program has captions.
  // Where the captions are: 'off', 'panel' (the column in this page) or
  // 'window' (popped out). The button is lit for either of the last two
  // and a click on it closes whichever is open; the two never coexist.
  var panelEl = document.getElementById('cc-panel');
  var ccMode = 'off', ccGen = 0, ccKey = '', popWin = null;
  try {
    var stored = localStorage.getItem('cc');
    ccMode = stored === '1' ? 'panel' : stored === 'window' ? 'window' : 'off';
  } catch (e) {}
  // A remembered window has to prove it is still there: it is asked
  // below and answers 'pong'; until then the captions count as off.
  var windowExpected = ccMode === 'window';
  if (windowExpected) ccMode = 'off';
  function seekTo(t) {
    dropRejoin();
    try { v.currentTime = t; } catch (err) {}
    var p = v.play();
    if (p && p.catch) p.catch(function () {});
  }
  var panel = panelEl && window.ccPanel ? ccPanel(
    document.getElementById('cc-list'), document.getElementById('cc-track'), {
      time: function () { return v.currentTime || 0; },
      duration: function () { return v.duration; },
      href: function (t) { return location.pathname + '#' + Math.floor(t) + 's'; },
      seek: seekTo
    }) : null;
  // The session id a pop-out window follows; sessionStorage is per tab
  // and survives reloads, so the window keeps following.
  var session = '';
  try {
    session = sessionStorage.getItem('ccsession') || '';
    if (!session) {
      session = Math.random().toString(36).slice(2, 12);
      sessionStorage.setItem('ccsession', session);
    }
  } catch (e) { session = String(Date.now()); }
  var bc = null;
  try { bc = new BroadcastChannel('mediaserver-player'); } catch (e) {}
  function ccPost() {
    if (!bc) return;
    bc.postMessage({ s: session, type: 'state', id: v.dataset.id, title: document.title,
      t: v.currentTime || 0, duration: v.duration, paused: v.paused });
  }
  if (bc) {
    ['timeupdate', 'seeked', 'play', 'pause', 'loadedmetadata'].forEach(function (ev) {
      v.addEventListener(ev, ccPost);
    });
    bc.onmessage = function (e) {
      var m = e.data;
      if (!m || m.s !== session) return;
      if (m.type === 'seek') seekTo(m.t);
      else if (m.type === 'hello' || m.type === 'pong') {
        // A window for this tab is alive (just opened, or found again
        // after this page reloaded): the captions are there.
        if (ccMode !== 'window') setMode('window');
        if (m.type === 'hello') ccPost();
      }
      else if (m.type === 'dock') setMode('panel');
      else if (m.type === 'bye' && ccMode === 'window') setMode('off');
    };
    if (windowExpected) bc.postMessage({ s: session, type: 'ping' });
    // Leaving (closing the tab, navigating away, reloading): tell the
    // window, which closes unless a player page in this tab comes back
    // within a few seconds — a reload, or a move to another program.
    addEventListener('pagehide', function () { bc.postMessage({ s: session, type: 'gone' }); });
  }
  function setMode(mode) {
    ccMode = mode;
    try { localStorage.setItem('cc', mode === 'panel' ? '1' : mode === 'window' ? 'window' : '0'); } catch (e) {}
    ccRefresh();
  }
  // The window closes on request — by message (this page may have
  // reloaded since it opened the window and lost its handle) and by the
  // handle when there is one.
  function closeWindow() {
    if (bc) bc.postMessage({ s: session, type: 'close' });
    if (popWin && !popWin.closed) { try { popWin.close(); } catch (e) {} }
    popWin = null;
    setMode('off');
  }
  // Sync the button, the page layout and the panel with the state and
  // whatever track the player carries right now. Called on toggle, after
  // an episode swap, and when an extracted track arrives.
  function ccRefresh() {
    var btn = document.getElementById('cc');
    if (!panelEl || !panel) return;
    var show = ccMode === 'panel' && !!btn && !btn.hidden;
    if (btn) {
      btn.setAttribute('aria-pressed', ccMode === 'off' ? 'false' : 'true');
      btn.classList.toggle('detached', ccMode === 'window');
      btn.title = ccMode === 'window'
        ? 'The captions are in their own window — click to close it'
        : 'Captions panel: every line along the running time — click one to jump there';
    }
    document.body.classList.toggle('cc', show);
    panelEl.hidden = !show;
    if (!show) return;
    var gen = ++ccGen, id = v.dataset.id;
    var trackEl = v.querySelector('track');
    if (!trackEl) {
      var note = document.getElementById('subs');
      ccKey = '';
      panel.empty(note && note.dataset.extract ? 'Extracting captions from the file…' : 'No captions for this program.');
      return;
    }
    var key = id + '|' + trackEl.src;
    if (key === ccKey && panel.hasCues()) { panel.layout(); panel.follow(true); return; }
    ccKey = '';
    panel.empty('Loading captions…');
    readCues(trackEl, function (list) {
      if (gen !== ccGen || v.dataset.id !== id) return;
      if (!list.length) { panel.empty('No captions for this program.'); return; }
      ccKey = key;
      panel.setCues(list);
    });
  }
  // Plain text of a cue: the browser's own rendering of the WebVTT markup
  // (<i>, <c>, entities), then any ASS-style {\an8} positioning the sidecar
  // carried through, newlines folded.
  function cueText(c) {
    var clean = function (t) { return t.replace(/\{\\[^}]*\}/g, '').replace(/\s+/g, ' ').trim(); };
    var parts = [];
    try {
      var frag = c.getCueAsHTML();
      // A voice span, <v Name>, is a span titled Name. Two or more in one
      // cue (a dashed exchange) become a line each; the rest is one line.
      var spans = frag.querySelectorAll('span[title]');
      if (spans.length > 1) {
        for (var i = 0; i < spans.length; i++) parts.push({ text: clean(spans[i].textContent), speaker: spans[i].title.trim() });
      } else {
        parts.push({ text: clean(frag.textContent), speaker: spans.length ? spans[0].title.trim() : '' });
      }
    } catch (e) {
      var raw = String(c.text || ''), re = /<v(?:\.[^ >]*)? ([^>]*)>([\s\S]*?)(?:<\/v>|$)/g, m, voiced = [];
      while ((m = re.exec(raw))) voiced.push({ text: clean(m[2].replace(/<[^>]*>/g, '')), speaker: m[1].trim() });
      if (voiced.length > 1) parts = voiced;
      else parts.push({ text: clean(raw.replace(/<[^>]*>/g, '')), speaker: voiced.length ? voiced[0].speaker : '' });
    }
    return parts.filter(function (p) { return p.text; });
  }
  // A track exposes its cues only once loaded and while not disabled (a
  // viewer may have switched captions off in the native controls);
  // 'hidden' loads them without drawing them.
  function readCues(trackEl, cb) {
    var tt = trackEl.track;
    function snap() {
      if (tt.mode === 'disabled') tt.mode = 'hidden';
      var out = [], list = tt.cues || [];
      for (var i = 0; i < list.length; i++) {
        var parts = cueText(list[i]);
        for (var j = 0; j < parts.length; j++) {
          out.push({ start: list[i].startTime, end: list[i].endTime, text: parts[j].text, speaker: parts[j].speaker });
        }
      }
      cb(out);
    }
    if (trackEl.readyState === 2) return snap();
    if (trackEl.readyState === 3) return cb([]);
    trackEl.addEventListener('load', snap, { once: true });
    trackEl.addEventListener('error', function () { cb([]); }, { once: true });
    if (tt.mode === 'disabled') tt.mode = 'hidden';
  }
  // Pop out: the captions in a window of their own (draggable to another
  // monitor), and the page gets its width back. Reusing the window name
  // brings an existing one forward instead of opening a second.
  function popOut() {
    var w = window.open('/captions/' + v.dataset.id + '?s=' + encodeURIComponent(session),
      'mediaserver-captions', 'popup=yes,width=440,height=820');
    if (w) { popWin = w; setMode('window'); }
  }
  if (panelEl && panel) {
    v.addEventListener('timeupdate', function () { panel.follow(false); });
    v.addEventListener('seeked', function () { panel.follow(false); });
    // Delegated: the button is swapped along with the episode.
    document.addEventListener('click', function (e) {
      var t = e.target;
      if (!t || !t.closest) return;
      if (t.closest('#cc')) {
        if (ccMode === 'window') closeWindow();
        else setMode(ccMode === 'panel' ? 'off' : 'panel');
      }
      else if (t.closest('#cc-close')) setMode('off');
      else if (t.closest('#cc-pop')) popOut();
    });
    ccRefresh();
  }
  function replaceById(id, doc) {
    var mine = document.getElementById(id), theirs = doc.getElementById(id);
    if (mine && theirs) mine.replaceWith(document.importNode(theirs, true));
  }
  function each(list, f) { Array.prototype.slice.call(list).forEach(f); }
  var prefix = location.pathname.replace(/[^\/]*$/, '');   // "/play/" or "/item/"
  function swapTo(id) {
    fetch(prefix + id).then(function (r) {
      if (!r.ok) throw 0;
      return r.text();
    }).then(function (html) {
      var doc = new DOMParser().parseFromString(html, 'text/html');
      var nv = doc.getElementById('player');
      if (!nv) throw 0;
      if (!v.ended) report('leave');   // the outgoing program's position
      v.pause();
      each(v.querySelectorAll('source, track'), function (n) { n.remove(); });
      if (nv.hasAttribute('poster')) v.setAttribute('poster', nv.getAttribute('poster'));
      else v.removeAttribute('poster');
      each(nv.querySelectorAll('source, track'), function (n) { v.appendChild(document.importNode(n, true)); });
      v.dataset.id = nv.dataset.id;
      v.dataset.next = nv.dataset.next || '';
      v.dataset.segments = nv.dataset.segments || '[]';
      v.dataset.track = nv.dataset.track || '';
      v.dataset.resume = nv.dataset.resume || '';
      loadSegs();
      if (skipBtn) skipBtn.hidden = true;
      document.title = doc.title;
      each(document.querySelectorAll('[data-swap]'), function (el) { replaceById(el.id, doc); });
      last = -1;
      history.pushState({ id: id }, '', prefix + id);
      v.load();
      var p = v.play();
      if (p && p.catch) p.catch(function () {});
      attachSubs();
      ccRefresh();     // the captions panel follows the new track
      ccPost();        // and so does a popped-out window
      var r = parseFloat(v.dataset.resume);
      if (r > 0) resumeAt(r);   // where the profile left the incoming episode
      else offerRejoin();       // else the tab's own stored position, if any
    }).catch(function () {
      location.href = prefix + id;   // plain navigation as the fallback
    });
  }
  v.addEventListener('ended', function () {
    savePos(v.dataset.id, 0);   // finished: no resume offer next time
    report('ended');
    if (box && box.checked && v.dataset.next) swapTo(v.dataset.next);
  });
  // Prior / next / next-up links: swap in place (plain clicks only —
  // modifier clicks keep their open-in-new-tab meaning).
  document.addEventListener('click', function (e) {
    var a = e.target && e.target.closest ? e.target.closest('a[data-swap-id]') : null;
    if (!a || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    swapTo(a.dataset.swapId);
  });
  // Back/forward across swapped episodes: just render whatever the URL says.
  window.addEventListener('popstate', function () { location.reload(); });

  // Pick up at t: seek once the metadata allows, with the "resuming at"
  // note. Stamping waits until the seek has happened, so a URL is never
  // rewritten with a position that was not acted on.
  function resumeAt(t) {
    honoured = false;
    var id = v.dataset.id;
    function seek() {
      if (v.dataset.id === id) { try { v.currentTime = t; } catch (e) {} }
      honoured = true;
    }
    if (v.readyState >= 1) seek();
    else v.addEventListener('loadedmetadata', seek, { once: true });
    showResuming(t);
  }
  // A #123s fragment wins (a shared or bookmarked position); then the
  // profile's stored position; else the tab's own is offered.
  var start = parseFloat((location.hash || '').replace(/[^0-9.]/g, ''));
  if (!(start > 0)) start = parseFloat(v.dataset.resume);
  if (start > 0) resumeAt(start);
  else offerRejoin();
})();
</script>"#;

/// "Series — Season N, Episode M" with the series and season linked into
/// their browse pages, so an episode reached via search (or a bookmark)
/// is one click from its siblings rather than a trip back to the root.
fn tv_context_html(series: &str, season: i64, episode: i64) -> String {
    format!(
        "<a href=\"/browse/{}\">{}</a> — <a href=\"/browse/{}\">Season {season}</a>, Episode {episode}",
        ObjectId::TvSeries(series.to_string()).to_id(),
        xml_escape(series),
        ObjectId::TvSeason { series: series.to_string(), season }.to_id(),
    )
}

/// "Artist — Album" (optionally ", track N") with the artist and album
/// linked into their browse pages. The browse tree keys on the album
/// artist when one is set, so the links use that even though the text
/// shows the track's own artist (the two differ on compilations).
fn music_context_html(detail: &media_db::queries::files::ItemDetail, with_track: bool) -> String {
    let Some(artist) = detail.artist.as_deref() else {
        return String::new();
    };
    let key_artist = detail.album_artist.as_deref().unwrap_or(artist).to_string();
    let mut out = format!(
        "<a href=\"/browse/{}\">{}</a>",
        ObjectId::MusicArtist(key_artist.clone()).to_id(),
        xml_escape(artist)
    );
    if let Some(album) = detail.album.as_deref() {
        out.push_str(&format!(
            " — <a href=\"/browse/{}\">{}</a>",
            ObjectId::MusicAlbum { artist: key_artist, album: album.to_string() }.to_id(),
            xml_escape(album)
        ));
        if let (true, Some(n)) = (with_track, detail.track_no) {
            out.push_str(&format!(", track {n}"));
        }
    }
    out
}

/// The episode (or track) before and after this one, in series (album)
/// order. Renditions of one episode are
/// merged there, so a lower-quality copy still finds its place. Movies
/// have no natural neighbours and get (None, None).
fn neighbours(
    conn: &rusqlite::Connection,
    detail: &files::ItemDetail,
) -> (Option<media_db::BrowseItem>, Option<media_db::BrowseItem>) {
    let siblings = match (detail.kind, &detail.series, detail.season) {
        // The whole series in season/episode order, so the last episode
        // of a season continues into the next season.
        (media_db::MediaKind::Tv, Some(series), _) => tv::series_episodes(conn, series),
        (media_db::MediaKind::Music, _, _) => {
            // Same keys the browse tree uses: album artist first, and the
            // "Unknown" placeholders for untagged files.
            let artist = detail
                .album_artist
                .as_deref()
                .or(detail.artist.as_deref())
                .unwrap_or("Unknown Artist");
            let album = detail.album.as_deref().unwrap_or("Unknown Album");
            music::tracks_for_album(conn, artist, album)
        }
        _ => return (None, None),
    };
    let Ok(mut siblings) = siblings else {
        return (None, None);
    };
    let Some(index) = siblings.iter().position(|item| {
        item.file_id == detail.file_id
            || item.renditions.iter().any(|r| r.file_id == detail.file_id)
    }) else {
        return (None, None);
    };
    let next = if index + 1 < siblings.len() {
        Some(siblings.remove(index + 1))
    } else {
        None
    };
    let prev = if index > 0 {
        Some(siblings.swap_remove(index - 1))
    } else {
        None
    };
    (prev, next)
}

fn neighbour_noun(kind: media_db::MediaKind) -> &'static str {
    match kind {
        media_db::MediaKind::Music => "song",
        _ => "episode",
    }
}

/// "03 - Title" for an episode (prefixed "S2 " when it is in a different
/// season than the one being viewed), "3. Title" for a track.
fn neighbour_label(kind: media_db::MediaKind, season: Option<i64>, item: &media_db::BrowseItem) -> String {
    match (kind, item.episode, item.track_no) {
        (media_db::MediaKind::Tv, Some(n), _) => {
            let prefix = match item.season {
                Some(s) if Some(s) != season => format!("S{s} "),
                _ => String::new(),
            };
            format!("{prefix}{n:02} - {}", xml_escape(&item.title))
        }
        (media_db::MediaKind::Music, _, Some(n)) => format!("{n}. {}", xml_escape(&item.title)),
        _ => xml_escape(&item.title),
    }
}

/// "« Prior episode: Title" on the left, "Next episode: Title »" on the
/// right.
fn neighbour_nav_html(
    kind: media_db::MediaKind,
    season: Option<i64>,
    prev: Option<&media_db::BrowseItem>,
    next: Option<&media_db::BrowseItem>,
) -> String {
    if prev.is_none() && next.is_none() {
        return String::new();
    }
    let noun = neighbour_noun(kind);
    let label = |item: &media_db::BrowseItem| neighbour_label(kind, season, item);
    // data-swap-id: with a player on the page the script swaps the
    // neighbour in without a navigation; otherwise a plain link.
    let prev_html = prev
        .map(|item| {
            format!(
                "<a href=\"/item/{0}\" data-swap-id=\"{0}\">« Prior {noun}: {1}</a>",
                item.file_id,
                label(item)
            )
        })
        .unwrap_or_default();
    let next_html = next
        .map(|item| {
            format!(
                "<a href=\"/item/{0}\" data-swap-id=\"{0}\">Next {noun}: {1} »</a>",
                item.file_id,
                label(item)
            )
        })
        .unwrap_or_default();
    // Empty spans keep a lone "next" on the right and a lone "prior" on
    // the left.
    format!(
        "<p class=\"siblings\"><span>{prev_html}</span><span>{next_html}</span></p>"
    )
}

/// In-browser player: native <video> controls, poster art, the .srt
/// sidecar as a selectable subtitle track, and the "CC" captions panel
/// that lists the track's lines along the running time.
async fn play_page(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    https: Option<Extension<Https>>,
) -> Response {
    let conn = state.db.lock().await;
    let detail = files::detail(&conn, id);
    let servable = files::servable(&conn, id);
    let (Ok(Some(detail)), Ok(Some(servable))) = (detail, servable) else {
        drop(conn);
        return StatusCode::NOT_FOUND.into_response();
    };
    let (prev, next) = neighbours(&conn, &detail);
    let segments = queries::segments::for_file(&conn, id).unwrap_or_default();
    drop(conn);
    // With a profile, the player reports where it gets to (data-track)
    // and picks up where that profile left off (data-resume, seconds).
    let profile = crate::watch::current(&state, &headers);
    let track = profile.is_some() && profiles::detail_key(&detail).is_some();
    let resume = crate::watch::resume_secs(&detail, &state, profile.as_ref());
    let watch_attrs = format!(
        "{}{}",
        if track { " data-track=\"1\"" } else { "" },
        resume.map(|t| format!(" data-resume=\"{t}\"")).unwrap_or_default()
    );
    let mut heading = xml_escape(&detail.title);
    if let Some(year) = detail.year {
        heading.push_str(&format!(" ({year})"));
    }
    // Which season/episode (or artist/album) this is — the thing you
    // otherwise had to click back to the detail page to remember.
    let context = match (&detail.series, detail.season, detail.episode) {
        (Some(series), Some(season), Some(episode)) => {
            tv_context_html(series, season, episode)
        }
        _ => music_context_html(&detail, false),
    };
    // Always present (hidden when empty) so an in-place episode swap has
    // an element to replace.
    let context_line = format!(
        "<p id=\"context\" data-swap style=\"color:#aaa;margin:.2em 0 .8em{}\">{context}</p>",
        if context.is_empty() { ";display:none" } else { "" }
    );

    // Everything the detail page knows, in a hover card on the "details"
    // link beside the heading — the same card the listings fetch.
    let mut card = info_card(id, &detail, &context, true);
    // Prior/next for serial programs. neighbours() orders the whole
    // series, so the last episode of a season leads into the next season
    // and vice versa; the links stay in the player (and swap in place).
    if prev.is_some() || next.is_some() {
        let noun = neighbour_noun(detail.kind);
        let link = |item: &media_db::BrowseItem, text: String| {
            format!("<a href=\"/play/{0}\" data-swap-id=\"{0}\">{text}</a>", item.file_id)
        };
        let prev_html = prev
            .as_ref()
            .map(|item| {
                link(item, format!("« Prior {noun}: {}", neighbour_label(detail.kind, detail.season, item)))
            })
            .unwrap_or_default();
        let next_html = next
            .as_ref()
            .map(|item| {
                link(item, format!("Next {noun}: {} »", neighbour_label(detail.kind, detail.season, item)))
            })
            .unwrap_or_default();
        card.push_str(&format!(
            "<span class=\"nav\"><span>{prev_html}</span><span>{next_html}</span></span>"
        ));
    }

    let poster = if detail.has_art {
        format!(" poster=\"/art/{id}\"")
    } else {
        String::new()
    };
    // Sidecar and cached subtitles are instant: a plain server-rendered
    // <track>. Extraction-needed subtitles (embedded track, no sidecar, no
    // cache yet) can take a minute of ffmpeg demuxing on a big file — so
    // the video starts immediately and a few lines of script fetch the
    // track asynchronously with a visible status, attaching it when ready.
    let instant_subs = sidecar::is_regular_within(&servable.abs_path.with_extension("srt"), sidecar::MAX_TEXT)
        || state.vtt_cache.join(format!("{id}.vtt")).is_file();
    let subs_note = |extract: bool, text: &str| {
        format!(
            "<p id=\"subs\" data-swap data-extract=\"{}\" style=\"color:#888;font-size:.85em\">{text}</p>",
            if extract { id.to_string() } else { String::new() }
        )
    };
    let (track, subs_async, has_subs) = if instant_subs {
        (
            format!(
                "<track kind=\"subtitles\" src=\"/subs/{id}.vtt\" \
                 srclang=\"en\" label=\"Subtitles\" default>"
            ),
            subs_note(false, ""),
            true,
        )
    } else if state
        .subs_inflight
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&id)
        || text_sub_stream(&state, id, &servable.abs_path).await.is_some()
    {
        (
            String::new(),
            subs_note(
                true,
                "⏳ Extracting subtitles from the file — the video can play meanwhile; \
                 captions appear when ready (may take a minute for large files)…",
            ),
            true,
        )
    } else {
        (String::new(), subs_note(false, ""), false)
    };
    // Episodes and album tracks continue into the next one when it ends;
    // the script swaps the player's contents in place (see PLAYER_SCRIPT).
    let next_id = next.as_ref().map(|n| n.file_id.to_string()).unwrap_or_default();
    let autonext = if detail.kind == media_db::MediaKind::Movies {
        String::new()
    } else {
        let noun = neighbour_noun(detail.kind);
        let next_note = match &next {
            Some(n) => format!(
                "Next up: <a href=\"/play/{0}\" data-swap-id=\"{0}\">{1}</a>",
                n.file_id,
                neighbour_label(detail.kind, detail.season, n)
            ),
            None => format!("This is the last {noun} available."),
        };
        format!(
            "<p class=\"controls\" style=\"color:#aaa;font-size:.9em\"><label><input type=\"checkbox\" \
             id=\"autonext\" checked> Auto-play next {noun}</label>\
             <span id=\"next-note\" data-swap>{next_note}</span></p>"
        )
    };
    // The "CC" toggle for the captions panel rides at the right border of
    // the hint line (skip hint left, resume notes centred); PLAYER_SCRIPT
    // fills the panel from the subtitle track. A program without captions
    // keeps the button hidden rather than absent, so an in-place episode
    // swap has an element to replace either way. The panel is fixed to
    // the right edge on desktop; on phones it flows in below the controls.
    let cc_hidden = if has_subs { "" } else { " hidden" };
    let panel = format!("<aside id=\"cc-panel\" hidden aria-label=\"Captions\">\
         <div class=\"head\"><span id=\"cc-title\">Captions</span><span class=\"tools\">\
         {CC_SPEAKERS_BUTTON}\
         <button type=\"button\" id=\"cc-pop\" title=\"Open the captions in a window of their own\" \
          aria-label=\"Pop the captions out into a window\">⧉</button>\
         <button type=\"button\" id=\"cc-close\" aria-label=\"Close the captions panel\">×</button>\
         </span></div>\
         <div id=\"cc-list\"><div id=\"cc-track\"></div></div></aside>");
    let og = item_og_meta(
        &request_base_url(&state, &headers, https.is_some()),
        &format!("/play/{id}"),
        &detail,
        &state.friendly_name,
    );
    // Skippable segments (intro/credits) for the script, seconds to match
    // currentTime. Kinds come from the schema's CHECK set, JSON-safe as-is.
    let segments_json = format!(
        "[{}]",
        segments
            .iter()
            .map(|s| {
                format!(
                    "{{\"kind\":\"{}\",\"start\":{},\"end\":{}}}",
                    s.kind.as_str(),
                    s.start_ms as f64 / 1000.0,
                    s.end_ms as f64 / 1000.0
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    );
    let head = page_head(&xml_escape(&tab_title(&detail)), &format!("{CC_STYLE}{PLAYER_STYLE}{og}"));
    let html = format!(
        "{head}<body class=\"player\">\
         <h2 id=\"heading\" data-swap style=\"margin-bottom:.1em\">\
         <a href=\"/\" class=\"home\" title=\"Home\" aria-label=\"Home\">⌂</a>{heading}\
         <span class=\"infowrap\"><a href=\"/item/{id}\">details</a>\
         <span class=\"card\">{card}</span></span></h2>{context_line}\
         <div class=\"videowrap\">\
         <video id=\"player\" controls controlslist=\"nofullscreen\" autoplay playsinline{poster} \
          data-id=\"{id}\" data-next=\"{next_id}\" data-segments=\"{segments_attr}\"{watch_attrs}>\
         <source src=\"/media/{id}\" type=\"{}\">{track}\
         Your browser cannot play this format.</video>\
         <button id=\"fs\" type=\"button\" title=\"Fullscreen (f)\" aria-label=\"Fullscreen\">⛶</button>\
         <button id=\"skipseg\" hidden style=\"position:absolute;right:1.2em;bottom:6em;\
          font-size:1em;padding:.55em 1.1em;background:rgba(15,15,15,.85);color:#fff;\
          border:1px solid #999;border-radius:4px;cursor:pointer\">Skip</button></div>\
         <p class=\"hint\"><span>← / → skip 10 seconds · space play/pause · f fullscreen</span>\
         <span id=\"rejoin\" hidden></span>\
         <span class=\"right\"><button id=\"cc\" type=\"button\" data-swap aria-pressed=\"false\" \
          aria-controls=\"cc-panel\" title=\"Captions panel: every line along the \
          running time — click one to jump there\"{cc_hidden}>CC</button></span></p>\
         {autonext}{panel}{subs_async}{CC_PANEL_SCRIPT}{PLAYER_SCRIPT}{PAGE_CLOSE}",
        xml_escape(&servable.mime),
        segments_attr = xml_escape(&segments_json)
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

/// The pop-out captions window for a program: the panel as a page of its
/// own, following the player tab that opened it (see CAPTIONS_SCRIPT).
async fn captions_page(State(state): State<Arc<AppState>>, Path(id): Path<i64>) -> Response {
    let detail = {
        let conn = state.db.lock().await;
        files::detail(&conn, id)
    };
    let Ok(Some(detail)) = detail else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let title = xml_escape(&tab_title(&detail));
    let head = page_head(&format!("Captions — {title}"), &format!("{CC_STYLE}{CAPTIONS_STYLE}"));
    let html = format!(
        "{head}<body class=\"captions\">\
         <aside id=\"cc-panel\" aria-label=\"Captions\">\
         <div class=\"head\"><span id=\"cc-title\">{title}</span><span class=\"tools\">\
         {CC_SPEAKERS_BUTTON}\
         <button type=\"button\" id=\"cc-dock\" title=\"Back into the player page\">dock</button>\
         </span></div>\
         <div id=\"cc-list\"><div id=\"cc-track\"></div></div></aside>\
         {CC_PANEL_SCRIPT}{CAPTIONS_SCRIPT}{PAGE_CLOSE}"
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

/// The details card for an item: poster, title and year, where it sits
/// (series/season or artist/album), the plot cut to a card's worth, and
/// a line of facts — IMDb rating linked to the entry, genre, director,
/// duration, resolution, codec, size. The player renders it inline on
/// its "details" link; the listings fetch it from
/// /card/{id} on hover.
fn info_card(id: i64, detail: &files::ItemDetail, context: &str, link_imdb: bool) -> String {
    let mut heading = xml_escape(&detail.title);
    if let Some(year) = detail.year {
        heading.push_str(&format!(" ({year})"));
    }
    let mut card = String::new();
    if detail.has_art {
        card.push_str(&format!("<img src=\"/art/{id}\" alt=\"\">"));
    }
    card.push_str(&format!("<strong>{heading}</strong>"));
    if !context.is_empty() {
        card.push_str(&format!("<br>{context}"));
    }
    if let Some(plot) = detail.plot.as_deref().filter(|p| !p.trim().is_empty()) {
        // Keep the card a card: truncate long synopses on a word boundary.
        card.push_str(&format!(
            "<span class=\"plot\">{}</span>",
            xml_escape(&truncate_words(plot, 400))
        ));
    }
    let mut facts: Vec<String> = Vec::new();
    // The rating links to the IMDb entry when we know it — the episode's
    // own tconst for TV, the film's for movies — on the player's card. A
    // listing's card is a hover card: nothing in it can be reached with
    // the pointer, and a link there only catches the keyboard on the way
    // through the list.
    let imdb = detail.imdb_id.as_deref().and_then(imdb_title_id).filter(|_| link_imdb);
    match (detail.rating, imdb) {
        (Some(rating), Some(id)) => facts.push(format!(
            "<a href=\"https://www.imdb.com/title/{id}/\">IMDb {rating:.1}</a>"
        )),
        (Some(rating), None) => facts.push(format!("IMDb {rating:.1}")),
        (None, Some(id)) => facts.push(format!("<a href=\"https://www.imdb.com/title/{id}/\">IMDb</a>")),
        (None, None) => {}
    }
    if let Some(aired) = &detail.aired {
        facts.push(format!("aired {}", xml_escape(&long_date(aired))));
    }
    if let Some(genre) = &detail.genre {
        facts.push(xml_escape(genre));
    }
    if let Some(director) = &detail.director {
        facts.push(format!("dir. {}", xml_escape(director)));
    }
    if let Some(ms) = detail.duration_ms {
        facts.push(human_duration(ms));
    }
    if let (Some(w), Some(h)) = (detail.width, detail.height) {
        facts.push(format!("{w}×{h}{}", if is_uhd(detail.width, detail.height) { " (4K)" } else { "" }));
    }
    if let Some(codec) = &detail.video_codec {
        facts.push(xml_escape(codec));
    }
    facts.push(human_size(detail.size));
    card.push_str(&format!("<span class=\"facts\">{}</span>", facts.join(" · ")));
    card
}

/// The details card as an HTML fragment, for hover cards that load on
/// demand (the listings). Escaped server-side like every page; the
/// page drops it into the card element as-is.
async fn card_fragment(State(state): State<Arc<AppState>>, Path(id): Path<i64>) -> Response {
    let detail = {
        let conn = state.db.lock().await;
        files::detail(&conn, id)
    };
    let Ok(Some(detail)) = detail else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let context = match (&detail.series, detail.season, detail.episode) {
        (Some(series), Some(season), Some(episode)) => tv_context_html(series, season, episode),
        _ => music_context_html(&detail, false),
    };
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "private, max-age=300"),
        ],
        info_card(id, &detail, &context, false),
    )
        .into_response()
}

/// "24" for whole rates, "23.976" for the NTSC-style fractions.
fn fps_label(fps: f64) -> String {
    if (fps - fps.round()).abs() < 0.005 {
        format!("{:.0}", fps.round())
    } else {
        format!("{fps:.3}").trim_end_matches('0').to_string()
    }
}

pub(crate) fn is_uhd(width: Option<i64>, height: Option<i64>) -> bool {
    width.unwrap_or(0) > 1920 || height.unwrap_or(0) > 1080
}

fn human_size(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn human_duration(ms: i64) -> String {
    let secs = ms / 1000;
    format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

/// Whether this browser is known not to play this file, as (what the
/// file is, the browser). Verified the hard way: Firefox neither
/// range-streams non-WebM Matroska (it downloads the whole file
/// linearly) nor, on most platforms, decodes HEVC; Safari does HEVC fine
/// (VideoToolbox) but cannot open the Matroska container at all.
fn unplayable(headers: &HeaderMap, detail: &files::ItemDetail) -> Option<(&'static str, &'static str)> {
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let is_firefox = user_agent.contains("Firefox/") && !user_agent.contains("Seamonkey");
    let is_safari = user_agent.contains("Safari/")
        && !user_agent.contains("Chrome/")
        && !user_agent.contains("Chromium/")
        && !user_agent.contains("CriOS/")
        && !user_agent.contains("Edg/");
    let is_mkv = detail.mime == "video/x-matroska";
    let is_hevc = matches!(detail.video_codec.as_deref(), Some("hevc") | Some("h265") | Some("x265"));
    if is_firefox && (is_mkv || is_hevc) {
        let what = match (is_mkv, is_hevc) {
            (true, true) => "an MKV with HEVC video",
            (true, false) => "an MKV file",
            _ => "HEVC video",
        };
        Some((what, "Firefox"))
    } else if is_safari && is_mkv {
        Some(("an MKV file", "Safari"))
    } else {
        None
    }
}

/// "193 kbps", "6.6 Mbps".
fn bitrate_label(kbps: i64) -> String {
    if kbps >= 1000 {
        format!("{:.1} Mbps", kbps as f64 / 1000.0)
    } else {
        format!("{kbps} kbps")
    }
}

/// What the file is, for the folded table on an item's page. A video's
/// audio figures say so: on their own they read as the picture's.
fn file_facts(detail: &files::ItemDetail, captions: Option<String>) -> Vec<(&'static str, String)> {
    let video = detail.kind != media_db::MediaKind::Music;
    let mut facts: Vec<(&str, String)> = Vec::new();
    if let Some(ms) = detail.duration_ms {
        facts.push(("Duration", human_duration(ms)));
    }
    if let (Some(w), Some(h)) = (detail.width, detail.height) {
        let fps = detail
            .frame_rate
            .map(|fps| format!(" @ {} fps", fps_label(fps)))
            .unwrap_or_default();
        facts.push(("Resolution", format!("{w} × {h}{fps}")));
    }
    let audio = detail.audio_profile.as_deref().or(detail.audio_codec.as_deref());
    match (&detail.video_codec, audio) {
        (Some(v), Some(a)) => facts.push(("Codecs", xml_escape(&format!("{v} video, {a} audio")))),
        (Some(v), None) => facts.push(("Codecs", xml_escape(&format!("{v} video")))),
        (None, Some(a)) => facts.push(("Codec", xml_escape(a))),
        (None, None) => {}
    }
    // The whole file's, picture and sound together. Bits per millisecond
    // are kilobits per second.
    if let Some(ms) = detail.duration_ms.filter(|ms| video && *ms > 0) {
        facts.push(("Bitrate", bitrate_label(detail.size.saturating_mul(8) / ms)));
    }
    if let Some(kbps) = detail.audio_bitrate {
        facts.push((if video { "Audio bitrate" } else { "Bitrate" }, bitrate_label(kbps)));
    }
    if let Some(hz) = detail.audio_sample_rate {
        let khz = hz as f64 / 1000.0;
        let label = if khz.fract() == 0.0 { format!("{khz:.0} kHz") } else { format!("{khz:.1} kHz") };
        facts.push((if video { "Audio sample rate" } else { "Sample rate" }, label));
    }
    if let Some(bits) = detail.audio_bit_depth {
        facts.push((if video { "Audio bit depth" } else { "Bit depth" }, format!("{bits}-bit")));
    }
    if let Some(n) = detail.audio_channels {
        let label = match n {
            1 => "mono".to_string(),
            2 => "stereo".to_string(),
            6 => "5.1".to_string(),
            8 => "7.1".to_string(),
            n => format!("{n} channels"),
        };
        facts.push((if video { "Audio channels" } else { "Channels" }, label));
    }
    if let Some(container) = &detail.container {
        facts.push(("Container", xml_escape(container)));
    }
    if let Some(captions) = captions {
        facts.push(("Captions", captions));
    }
    facts.push(("File size", human_size(detail.size)));
    facts.push(("MIME type", xml_escape(&detail.mime)));
    facts.push(("Added", xml_escape(&detail.added_at_text)));
    facts.push(("File", xml_escape(&detail.rel_path)));
    facts
}

/// Detail page: a banner with what a viewer wants to know and do, what
/// is next to it, and what the file is folded away below.
async fn item_page(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    https: Option<Extension<Https>>,
) -> Response {
    let conn = state.db.lock().await;
    let detail = files::detail(&conn, id);
    let genre_pairs = queries::genres_for_file(&conn, id).unwrap_or_default();
    let director_pairs = queries::directors_for_file(&conn, id).unwrap_or_default();
    let servable = files::servable(&conn, id).ok().flatten();
    let detail = match detail {
        Ok(Some(d)) => d,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            tracing::warn!("item {id}: {err:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let (prev, next) = neighbours(&conn, &detail);
    // The rest of a film's franchise.
    let franchise: Vec<media_db::BrowseItem> = detail
        .collection
        .as_deref()
        .and_then(|name| queries::movies::by_franchise(&conn, name).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|f| f.file_id != id && !f.renditions.iter().any(|r| r.file_id == id))
        .collect();
    let profile = crate::watch::current(&state, &headers);
    let bar = ui::bar(&conn, ui::Tab::Section(detail.kind), (&ObjectId::Root, "", ""), profile.as_ref());
    drop(conn);
    let music = detail.kind == media_db::MediaKind::Music;
    let nav = neighbour_nav_html(detail.kind, detail.season, prev.as_ref(), next.as_ref());

    // Which captions a video has: "web" ones the pages serve from a
    // same-name .srt sidecar, and text tracks embedded in the file.
    let mut captions = None;
    if let Some(servable) = servable.as_ref().filter(|_| !music) {
        // Bitmap-only tracks count: a player like VLC draws them,
        // even though the web player cannot.
        let web = sidecar::is_regular_within(&servable.abs_path.with_extension("srt"), sidecar::MAX_TEXT);
        let embedded = match embedded_subs(&state, id, &servable.abs_path).await {
            EmbeddedSubs::Text(_) => Some("Embedded"),
            EmbeddedSubs::BitmapOnly => Some("Embedded (bitmap: for players such as VLC, not the web player)"),
            EmbeddedSubs::None => None,
        };
        captions = Some(match (embedded, web) {
            (Some(e), true) => format!("{e} and web (.srt sidecar)"),
            (Some(e), false) => e.to_string(),
            (None, true) => "Web (.srt sidecar)".to_string(),
            (None, false) => "None".to_string(),
        });
    }

    // Genre and director labels link into their browse categories.
    let links = |prefix: &str, pairs: &[(i64, String)], plain: Option<&String>| -> Option<String> {
        if pairs.is_empty() {
            return plain.map(|p| xml_escape(p));
        }
        let list: Vec<String> = pairs
            .iter()
            .map(|(id, name)| format!("<a href=\"/browse/{prefix}:{id}\">{}</a>", xml_escape(name)))
            .collect();
        Some(list.join(", "))
    };
    let genre_prefix = if music { "mu:genre" } else { "mv:genre" };
    let hero = ui::Hero {
        art: detail.has_art.then(|| format!("/art/{id}")),
        kicker_html: match (&detail.series, detail.season, detail.episode) {
            (Some(series), Some(season), Some(episode)) => tv_context_html(series, season, episode),
            _ => music_context_html(&detail, true),
        },
        title: detail.title.clone(),
        meta_html: [
            detail.rating.map(ui::star),
            detail.year.map(|y| y.to_string()),
            detail.aired.as_deref().map(|d| format!("Aired {}", xml_escape(&long_date(d)))),
            detail.duration_ms.and_then(ui::running_time),
            links(genre_prefix, &genre_pairs, detail.genre.as_ref()),
            links("mv:director", &director_pairs, detail.director.as_ref()).map(|d| format!("Directed by {d}")),
            (!music && is_uhd(detail.width, detail.height)).then(|| "<span class=\"chip\">4K</span>".to_string()),
        ]
        .into_iter()
        .flatten()
        .collect(),
        plot: detail.plot.clone(),
        acts_html: if music {
            String::new() // the player itself is on the page, below
        } else {
            let resuming = crate::watch::resume_secs(&detail, &state, profile.as_ref()).is_some();
            format!(
                "<a class=\"btn go\" href=\"/play/{id}\">▶ {}</a>{}\
                 <a class=\"btn\" href=\"/media/{id}\" title=\"The file itself, for VLC and other players\">Direct stream</a>{}",
                if resuming { "Resume" } else { "Play" },
                crate::watch::detail_marks(&detail, &state, profile.as_ref()),
                detail.imdb_id.as_deref().and_then(imdb_title_id).map(browse::imdb_button).unwrap_or_default()
            )
        },
        ..ui::Hero::default()
    }
    .html();
    let rows: String = file_facts(&detail, captions)
        .iter()
        .map(|(k, v)| format!("<tr><td>{k}</td><td>{v}</td></tr>"))
        .collect();
    let file = format!(
        "<details class=\"file\"><summary>File details</summary><table class=\"facts-table\">{rows}</table></details>"
    );
    let og = item_og_meta(
        &request_base_url(&state, &headers, https.is_some()),
        &format!("/item/{id}"),
        &detail,
        &state.friendly_name,
    );
    let head = page_head(&xml_escape(&tab_title(&detail)), &og);
    let html = if music {
        // The player lives on the detail page itself, and the next track
        // is swapped in place when one ends (see PLAYER_SCRIPT): the
        // regions marked data-swap are replaced, the <audio> stays.
        let next_note = match &next {
            Some(n) => format!(
                "Next up: <a href=\"/item/{0}\" data-swap-id=\"{0}\">{1}</a>",
                n.file_id,
                neighbour_label(detail.kind, detail.season, n)
            ),
            None => "This is the last song available.".to_string(),
        };
        let next_id = next.as_ref().map(|n| n.file_id.to_string()).unwrap_or_default();
        format!(
            "{head}<body>{bar}<div id=\"above\" data-swap>{hero}</div>\
             <main><div class=\"deck\">\
             <audio id=\"player\" controls preload=\"metadata\" data-id=\"{id}\" data-next=\"{next_id}\">\
             <source src=\"/media/{id}\" type=\"{mime}\"></audio>\
             <p class=\"controls\"><label><input type=\"checkbox\" id=\"autonext\" checked> Auto-play next song</label>\
             <span id=\"next-note\" data-swap>{next_note}</span>\
             <span id=\"direct\" data-swap><a href=\"/media/{id}\">Direct stream</a></span></p>\
             <p id=\"resume\"></p></div>\
             <div id=\"below\" data-swap>{nav}{file}</div></main>{PLAYER_SCRIPT}{PAGE_CLOSE}",
            mime = xml_escape(&detail.mime)
        )
    } else {
        let warning = unplayable(&headers, &detail)
            .map(|(what, browser)| {
                format!(
                    "<p class=\"warn\">This is {what}, which {browser} likely cannot play — it may download \
                     the entire file without ever starting. Use the direct stream link in VLC instead.</p>"
                )
            })
            .unwrap_or_default();
        let states = profile.as_ref().map(|p| crate::watch::states_for(&state, p, franchise.iter()));
        let others: String = franchise.iter().map(|f| ui::film_tile(f, states.as_ref())).collect();
        let collection = detail.collection.clone().unwrap_or_default();
        let all = format!("/browse/{}", ObjectId::MoviesFranchise(collection.clone()).to_id());
        let body = format!(
            "{hero}<main>{warning}{nav}{}{file}</main>",
            ui::strip(&collection, Some(&all), &others)
        );
        format!("{head}<body>{bar}{body}{}{PAGE_CLOSE}", scripts_for(&body))
    };
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

fn icon_response(bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png".to_string()),
            (header::CACHE_CONTROL, "max-age=86400".to_string()),
        ],
        bytes,
    )
        .into_response()
}

fn soap_fault(code: u32, description: &str) -> Response {
    let mut resp = xml_response(soap::fault(code, description));
    *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    resp
}

async fn cds_control(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let action = headers
        .get("soapaction")
        .and_then(|v| v.to_str().ok())
        .and_then(soap::action_from_header)
        .unwrap_or_default();
    let update_id = state.update_id.load(Ordering::Relaxed);

    match action.as_str() {
        "Browse" => browse(&state, &body, update_id).await,
        "GetSystemUpdateID" => xml_response(soap::envelope(
            CDS_SERVICE,
            "GetSystemUpdateID",
            &[("Id", update_id.to_string())],
        )),
        "GetSearchCapabilities" => xml_response(soap::envelope(
            CDS_SERVICE,
            "GetSearchCapabilities",
            &[(
                "SearchCaps",
                "dc:title,upnp:class,upnp:artist,upnp:album,upnp:genre".to_string(),
            )],
        )),
        "GetSortCapabilities" => xml_response(soap::envelope(
            CDS_SERVICE,
            "GetSortCapabilities",
            &[("SortCaps", String::new())],
        )),
        "Search" => search_action(&state, &body, update_id).await,
        other => {
            tracing::debug!("unsupported CDS action {other:?}");
            soap_fault(401, "Invalid Action")
        }
    }
}

/// Which of `total` entries to answer a request for `count` from `start`
/// with; a count of 0 asks for all there are.
fn page_range(start: usize, count: usize, total: usize) -> std::ops::Range<usize> {
    let start = start.min(total);
    let end = if count == 0 { total } else { start.saturating_add(count).min(total) };
    start..end
}

async fn browse(state: &AppState, body: &str, update_id: u32) -> Response {
    let object_id = soap::param(body, "ObjectID").unwrap_or_else(|| "0".into());
    let browse_flag =
        soap::param(body, "BrowseFlag").unwrap_or_else(|| "BrowseDirectChildren".into());
    let starting_index: usize = soap::param(body, "StartingIndex")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let requested_count: usize = soap::param(body, "RequestedCount")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let Some(oid) = ObjectId::parse(&object_id) else {
        return soap_fault(701, "No such object");
    };

    let conn = state.db.lock().await;
    let (didl_xml, number_returned, total_matches) = if browse_flag == "BrowseMetadata" {
        match tree::browse_metadata(&conn, &oid) {
            Ok(mut entry) => {
                folders::decorate_one(state, &conn, &mut entry);
                (didl::render(&[entry], &state.base_url), 1usize, 1usize)
            }
            Err(err) => {
                tracing::debug!("BrowseMetadata {object_id:?} failed: {err:#}");
                return soap_fault(701, "No such object");
            }
        }
    } else {
        match tree::browse_children(&conn, &oid, state.recent_count) {
            Ok(mut entries) => {
                folders::decorate(state, &conn, &oid, &mut entries);
                let page = &entries[page_range(starting_index, requested_count, entries.len())];
                (didl::render(page, &state.base_url), page.len(), entries.len())
            }
            Err(err) => {
                tracing::warn!("Browse {object_id:?} failed: {err:#}");
                return soap_fault(701, "No such object");
            }
        }
    };
    drop(conn);

    xml_response(soap::envelope(
        CDS_SERVICE,
        "Browse",
        &[
            ("Result", xml_escape(&didl_xml)),
            ("NumberReturned", number_returned.to_string()),
            ("TotalMatches", total_matches.to_string()),
            ("UpdateID", update_id.to_string()),
        ],
    ))
}

/// ContentDirectory Search: the same scoped search the web UI uses,
/// rendered as DIDL. Clients search within a container id, so the scope
/// is any node of the virtual tree. An answer holds SEARCH_LIMIT items at
/// most, however many are asked for; TotalMatches says how many there are.
async fn search_action(state: &AppState, body: &str, update_id: u32) -> Response {
    let container_id = soap::param(body, "ContainerID").unwrap_or_else(|| "0".into());
    let criteria = soap::param(body, "SearchCriteria").unwrap_or_default();
    let starting_index: usize = soap::param(body, "StartingIndex")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let requested_count: usize = soap::param(body, "RequestedCount")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let Some(scope) = ObjectId::parse(&container_id) else {
        return soap_fault(701, "No such object");
    };
    let (terms, classes) = parse_search_criteria(&criteria);

    let conn = state.db.lock().await;
    let found = search_scope(&conn, &scope, &terms, &classes, state.recent_count);
    drop(conn);
    let mut found = match found {
        Ok(f) => f,
        Err(err) => {
            tracing::warn!("Search {criteria:?} in {container_id}: {err:#}");
            return soap_fault(720, "Search failed");
        }
    };

    let total = found.len();
    let mut page: Vec<_> = found.drain(page_range(starting_index, requested_count, total)).collect();
    page.truncate(SEARCH_LIMIT);
    let returned = page.len();
    let didl_xml = didl::render(&tree::entries_for(&scope, page), &state.base_url);

    xml_response(soap::envelope(
        CDS_SERVICE,
        "Search",
        &[
            ("Result", xml_escape(&didl_xml)),
            ("NumberReturned", returned.to_string()),
            ("TotalMatches", total.to_string()),
            ("UpdateID", update_id.to_string()),
        ],
    ))
}

async fn cms_control(headers: HeaderMap, _body: String) -> Response {
    let action = headers
        .get("soapaction")
        .and_then(|v| v.to_str().ok())
        .and_then(soap::action_from_header)
        .unwrap_or_default();

    match action.as_str() {
        "GetProtocolInfo" => xml_response(soap::envelope(
            CMS_SERVICE,
            "GetProtocolInfo",
            &[("Source", xml_escape(&source_protocol_info())), ("Sink", String::new())],
        )),
        "GetCurrentConnectionIDs" => xml_response(soap::envelope(
            CMS_SERVICE,
            "GetCurrentConnectionIDs",
            &[("ConnectionIDs", "0".to_string())],
        )),
        "GetCurrentConnectionInfo" => xml_response(soap::envelope(
            CMS_SERVICE,
            "GetCurrentConnectionInfo",
            &[
                ("RcsID", "-1".to_string()),
                ("AVTransportID", "-1".to_string()),
                ("ProtocolInfo", String::new()),
                ("PeerConnectionManager", String::new()),
                ("PeerConnectionID", "-1".to_string()),
                ("Direction", "Output".to_string()),
                ("Status", "OK".to_string()),
            ],
        )),
        other => {
            tracing::debug!("unsupported CMS action {other:?}");
            soap_fault(401, "Invalid Action")
        }
    }
}

/// The raw art bytes and their MIME type for an art source. Blocking
/// (file reads, tag parsing) — call from spawn_blocking.
pub(crate) fn read_art(source: files::ArtSource) -> anyhow::Result<(Vec<u8>, String)> {
    let bytes = match source {
        files::ArtSource::File(path) => sidecar::read_capped(&path, sidecar::MAX_IMAGE)?,
        files::ArtSource::Embedded(media_path) => {
            use lofty::file::TaggedFileExt;
            let tagged = lofty::read_from_path(&media_path)?;
            let tag = tagged
                .primary_tag()
                .or_else(|| tagged.first_tag())
                .ok_or_else(|| anyhow::anyhow!("no tag"))?;
            let picture = tag
                .pictures()
                .first()
                .ok_or_else(|| anyhow::anyhow!("no embedded picture"))?;
            let data = picture.data();
            anyhow::ensure!(data.len() as u64 <= sidecar::MAX_IMAGE, "embedded picture too large");
            data.to_vec()
        }
    };
    let mime = image_mime(&bytes).ok_or_else(|| anyhow::anyhow!("art is not an image"))?;
    Ok((bytes, mime.to_string()))
}

/// The picture in an image file, if there is one.
pub(crate) fn decode_art(bytes: &[u8]) -> Option<image::DynamicImage> {
    // Decode under limits: a crafted poster (a 40000×40000 PNG is a few
    // KB on disk) must not turn a preview fetch into a multi-GB decode.
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    limits.max_alloc = Some(256 * 1024 * 1024);
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    reader.limits(limits);
    reader.decode().ok()
}

/// Whether the client holds the version with this ETag already.
pub(crate) fn has_copy(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"))
}

/// Art downscaled for link-preview cards: a JPEG capped at 900px on the
/// long edge (a 2:3 poster becomes 600×900). Preview scrapers silently
/// drop images beyond a few hundred KB, which full-size posters routinely
/// exceed. Art that fails to decode — or is already small — passes
/// through unchanged.
fn og_art(bytes: Vec<u8>, mime: String) -> (Vec<u8>, String) {
    const MAX_EDGE: u32 = 900;
    let Some(img) = decode_art(&bytes) else {
        return (bytes, mime);
    };
    let img = if img.width().max(img.height()) > MAX_EDGE {
        img.resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::Lanczos3)
    } else if mime == "image/jpeg" {
        return (bytes, mime);
    } else {
        img
    };
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82);
    match encoder.encode_image(&img.to_rgb8()) {
        Ok(()) => (out, "image/jpeg".to_string()),
        Err(_) => (bytes, mime),
    }
}

/// `?v=` on an art URL: the page vouches for the version (see art_url),
/// so the response may live in caches for a year.
#[derive(serde::Deserialize)]
struct ArtQuery {
    #[serde(default)]
    v: Option<String>,
}

async fn serve_art_variant(
    state: Arc<AppState>,
    id: i64,
    social: bool,
    request_headers: &HeaderMap,
    versioned: bool,
) -> Response {
    let source = {
        let conn = state.db.lock().await;
        files::art_source(&conn, id)
    };
    let source = match source {
        Ok(Some(s)) => s,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            tracing::warn!("looking up art {id}: {err:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    // Validators from the file the art comes from (the media file itself
    // for an embedded picture): a client holding a copy revalidates for a
    // 304 instead of downloading again, and a versioned URL never asks.
    let path = match &source {
        files::ArtSource::File(p) | files::ArtSource::Embedded(p) => p.clone(),
    };
    let stamp = std::fs::metadata(&path)
        .ok()
        .and_then(|m| Some((m.modified().ok()?, m.len())));
    let etag = stamp.map(|(mtime, len)| {
        let secs = mtime
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("\"{secs:x}-{len:x}{}\"", if social { "-og" } else { "" })
    });
    let cache_control = if versioned {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=86400, stale-while-revalidate=604800"
    };
    if let Some(etag) = &etag {
        if has_copy(request_headers, etag) {
            return (
                StatusCode::NOT_MODIFIED,
                [
                    (header::ETAG, etag.clone()),
                    (header::CACHE_CONTROL, cache_control.to_string()),
                ],
            )
                .into_response();
        }
    }
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<(Vec<u8>, String)> {
        let (bytes, mime) = read_art(source)?;
        Ok(if social { og_art(bytes, mime) } else { (bytes, mime) })
    })
    .await;
    match result {
        Ok(Ok((bytes, mime))) => {
            let mut response = (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CACHE_CONTROL, cache_control.to_string()),
                ],
                bytes,
            )
                .into_response();
            if let (Some(etag), Some((mtime, _))) = (etag, stamp) {
                let h = response.headers_mut();
                if let Ok(v) = HeaderValue::from_str(&etag) {
                    h.insert(header::ETAG, v);
                }
                if let Ok(v) = HeaderValue::from_str(&httpdate::fmt_http_date(mtime)) {
                    h.insert(header::LAST_MODIFIED, v);
                }
            }
            response
        }
        // The catalog says this item HAS art, so a read failure now is
        // transient (spun-down drive, EIO, a file mid-replacement) — not
        // "no such art". 404 is authoritative and clients cache it, which
        // turns a momentary blip into a permanently missing poster.
        Ok(Err(err)) => {
            tracing::warn!("art {id} temporarily unavailable: {err:#}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CACHE_CONTROL, "no-store")],
            )
                .into_response()
        }
        Err(err) => {
            tracing::warn!("art task failed: {err}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn serve_art(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(q): Query<ArtQuery>,
    headers: HeaderMap,
) -> Response {
    serve_art_variant(state, id, false, &headers, q.v.is_some()).await
}

/// The og:image target: the same art, sized for preview cards.
async fn serve_art_og(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(q): Query<ArtQuery>,
    headers: HeaderMap,
) -> Response {
    serve_art_variant(state, id, true, &headers, q.v.is_some()).await
}

async fn serve_media(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    request: Request,
) -> Response {
    let servable = {
        let conn = state.db.lock().await;
        files::servable(&conn, id)
    };
    let servable = match servable {
        Ok(Some(s)) => s,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            tracing::warn!("looking up file {id}: {err:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // ServeFile handles Range/If-* headers and conditional responses.
    let result = ServeFile::new(&servable.abs_path).oneshot(request).await;
    let mut response = match result {
        Ok(resp) => resp.map(Body::new),
        Err(err) => {
            tracing::warn!("serving {}: {err}", servable.abs_path.display());
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let headers = response.headers_mut();
    if let Ok(value) = servable.mime.parse() {
        headers.insert(header::CONTENT_TYPE, value);
    }
    if let Ok(value) = format!("http-get:*:{}:{}", servable.mime, DLNA_FEATURES).parse() {
        headers.insert("contentFeatures.dlna.org", value);
    }
    headers.insert("transferMode.dlna.org", "Streaming".parse().unwrap());
    response
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn encoded(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
        let img = image::DynamicImage::new_rgb8(width, height);
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn og_art_downscales_to_capped_jpeg() {
        let poster = encoded(1200, 1800, image::ImageFormat::Png);
        let (bytes, mime) = og_art(poster, "image/png".to_string());
        assert_eq!(mime, "image/jpeg");
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (600, 900));
    }

    #[test]
    fn og_art_passes_small_jpeg_through() {
        let small = encoded(400, 600, image::ImageFormat::Jpeg);
        let (bytes, mime) = og_art(small.clone(), "image/jpeg".to_string());
        assert_eq!(mime, "image/jpeg");
        assert_eq!(bytes, small);
    }

    #[test]
    fn og_art_leaves_undecodable_bytes_alone() {
        let junk = b"not an image".to_vec();
        let (bytes, mime) = og_art(junk.clone(), "image/jpeg".to_string());
        assert_eq!((bytes, mime), (junk, "image/jpeg".to_string()));
    }

    #[test]
    fn truncate_words_cuts_on_a_word_boundary() {
        assert_eq!(truncate_words("short enough", 300), "short enough");
        let long = "word ".repeat(100);
        let cut = truncate_words(&long, 30);
        assert!(cut.ends_with('…'));
        assert!(cut.chars().count() <= 31);
        assert!(!cut.trim_end_matches('…').ends_with(' '));
    }

    const EPISODES: usize = 530;
    const FILMS: usize = 60;
    const SONGS: usize = 40;

    /// A server's state over a catalog in `dir`.
    pub(crate) fn state_over(conn: Connection, dir: &std::path::Path) -> Arc<AppState> {
        Arc::new(AppState {
            db: tokio::sync::Mutex::new(conn),
            profiles: std::sync::Mutex::new(crate::profiles::open(&dir.join("media.db")).unwrap()),
            update_id: AtomicU32::new(1),
            counts: Default::default(),
            uuid: String::new(),
            friendly_name: "Test".into(),
            base_url: "http://127.0.0.1".into(),
            icon: Default::default(),
            recent_count: 25,
            continue_count: 25,
            max_profiles: 1,
            write_limit: Default::default(),
            ffmpeg: String::new(),
            ffprobe: String::new(),
            studio: folders::Studio::new(dir, None),
            vtt_cache: dir.to_path_buf(),
            probes: Arc::new(tokio::sync::Semaphore::new(1)),
            tls: None,
            subs_inflight: Default::default(),
            events: Default::default(),
        })
    }

    /// A server over a library of its own, bigger than one search answer:
    /// the episodes all in one folder, the songs all of one name.
    fn big_library(dir: &std::path::Path) -> Arc<AppState> {
        use media_db::MediaKind::*;
        let db_path = dir.join("media.db");
        let conn = media_db::open_rw(&db_path).unwrap();
        let kinds = [("/tv", Tv), ("/films", Movies), ("/music", Music)].map(|(path, kind)| (path.to_string(), kind));
        let roots = files::sync_roots(&conn, &kinds).unwrap();
        let add = |kind: media_db::MediaKind, name: String| {
            let root = roots.iter().find(|r| r.kind == kind).unwrap();
            let id = files::upsert_pending(&conn, root.id, &name, 1, 1, kind, "video/mp4").unwrap();
            files::mark_ready(&conn, id).unwrap();
            id
        };
        conn.execute_batch("BEGIN").unwrap();
        for n in 0..EPISODES {
            conn.execute(
                "INSERT INTO tv_episodes(file_id, series, season, episode, title) VALUES (?1, 'Long Runner', ?2, ?3, 'Pilot')",
                [add(Tv, format!("e{n}.mp4")), (n / 50 + 1) as i64, (n % 50 + 1) as i64],
            )
            .unwrap();
        }
        for n in 0..FILMS {
            let id = add(Movies, format!("f{n}.mp4"));
            conn.execute("INSERT INTO movies(file_id, title, sort_title, year) VALUES (?1, 'Remake', 'Remake', ?2)", [id, 1950 + n as i64])
                .unwrap();
        }
        for n in 0..SONGS {
            let id = add(Music, format!("s{n}.mp3"));
            conn.execute("INSERT INTO music_tracks(file_id, title, artist, album) VALUES (?1, 'Untitled', 'Band', 'Album')", [id])
                .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
        state_over(conn, dir)
    }

    /// One Search or Browse as a client sends it: the ids in the answer,
    /// which NumberReturned must agree with, and TotalMatches.
    async fn ask(state: &Arc<AppState>, action: &str, container: &str, criteria: &str, start: usize, count: usize) -> (Vec<String>, usize) {
        let body = format!(
            "<s:Envelope xmlns:s=\"x\"><s:Body><u:{action} xmlns:u=\"y\"><ContainerID>{container}</ContainerID>\
             <ObjectID>{container}</ObjectID><BrowseFlag>BrowseDirectChildren</BrowseFlag>\
             <SearchCriteria>{}</SearchCriteria><StartingIndex>{start}</StartingIndex>\
             <RequestedCount>{count}</RequestedCount></u:{action}></s:Body></s:Envelope>",
            xml_escape(criteria)
        );
        let mut headers = HeaderMap::new();
        headers.insert("soapaction", format!("\"{CDS_SERVICE}#{action}\"").parse().unwrap());
        let answer = cds_control(State(state.clone()), headers, body).await;
        assert_eq!(answer.status(), StatusCode::OK);
        let answer = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        let answer = std::str::from_utf8(&answer).unwrap();
        let number = |name: &str| soap::param(answer, name).unwrap().parse::<usize>().unwrap();
        let ids: Vec<String> = soap::param(answer, "Result")
            .unwrap()
            .split("<item id=\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap().to_string())
            .collect();
        assert_eq!(ids.len(), number("NumberReturned"));
        (ids, number("TotalMatches"))
    }

    /// Everything there is, a page at a time until one comes back empty.
    async fn page_through(state: &Arc<AppState>, action: &str, container: &str, criteria: &str, count: usize) -> Vec<String> {
        let mut all: Vec<String> = Vec::new();
        loop {
            let (ids, total) = ask(state, action, container, criteria, all.len(), count).await;
            if ids.is_empty() {
                assert_eq!(all.len(), total, "{action} {container} {criteria} by {count}");
                let distinct: std::collections::HashSet<&String> = all.iter().collect();
                assert_eq!(distinct.len(), total, "{action} {container} {criteria} by {count}: repeats");
                return all;
            }
            all.extend(ids);
        }
    }

    #[tokio::test]
    async fn search_and_browse_page_to_the_end() {
        const VIDEO: &str = "upnp:class derivedfrom \"object.item.videoItem\"";
        let dir = std::env::temp_dir().join(format!("cds-paging-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = big_library(&dir);

        // Whatever the page size, 0 and more than an answer holds included.
        let by_hundred = page_through(&state, "Search", "0", VIDEO, 100).await;
        assert_eq!(by_hundred.len(), EPISODES + FILMS);
        for count in [0, 97, 500, 2000] {
            assert_eq!(page_through(&state, "Search", "0", VIDEO, count).await, by_hundred, "by {count}");
        }
        assert_eq!(page_through(&state, "Search", "tv", VIDEO, 100).await.len(), EPISODES);
        assert_eq!(page_through(&state, "Search", "0", "*", 200).await.len(), EPISODES + FILMS + SONGS);
        assert_eq!(page_through(&state, "Search", "0", "dc:title contains \"untitled\"", 7).await.len(), SONGS);

        let (first, total) = ask(&state, "Search", "0", VIDEO, 0, 0).await;
        assert_eq!((first.len(), total), (SEARCH_LIMIT, EPISODES + FILMS));
        assert_eq!(ask(&state, "Search", "0", VIDEO, 9999, 10).await, (vec![], EPISODES + FILMS));

        // The web page shows as many, and says of how many.
        let query = SearchQuery { q: "pilot".into(), scope: "tv".into() };
        let page = search_page(State(state.clone()), HeaderMap::new(), Query(query)).await;
        let page = axum::body::to_bytes(page.into_body(), usize::MAX).await.unwrap();
        let page = String::from_utf8_lossy(&page);
        assert!(page.contains("530 matches in TV Shows (showing the first 500)") || page.contains("530 matches in Series (showing the first 500)"));

        // The episodes' folder, whole and in pages; Browse has no limit.
        let folder = {
            let conn = state.db.lock().await;
            let root = files::roots_of_kind(&conn, media_db::MediaKind::Tv).unwrap()[0].id;
            ObjectId::Dir { root_id: root, rel_dir: String::new() }.to_id()
        };
        let (whole, total) = ask(&state, "Browse", &folder, "", 0, 0).await;
        assert_eq!((whole.len(), total), (EPISODES, EPISODES));
        assert_eq!(page_through(&state, "Browse", &folder, "", 97).await, whole);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn search_keeps_to_the_class_asked_for() {
        let dir = std::env::temp_dir().join(format!("cds-class-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = big_library(&dir);
        for (criteria, matches) in [
            ("upnp:class derivedfrom \"object.item.videoItem.movie\"", FILMS),
            ("upnp:class = \"object.item.videoItem.movie\" and dc:title contains \"remake\"", FILMS),
            ("upnp:class derivedfrom \"object.item.videoItem\"", FILMS + EPISODES),
            ("upnp:class derivedfrom \"object.item.videoItem.videoBroadcast\"", 0),
            ("upnp:class derivedfrom \"object.item.video\"", 0),
            ("upnp:class contains \"videoItem\"", FILMS + EPISODES),
            ("upnp:class derivedfrom \"object.item.audioItem\"", SONGS),
            ("upnp:class derivedfrom \"object.item.imageItem\"", 0),
            ("upnp:class derivedfrom \"object.container.album\"", 0),
            ("upnp:class derivedfrom \"object.item\"", FILMS + EPISODES + SONGS),
            (
                "(upnp:class derivedfrom \"object.item.audioItem\" or upnp:class derivedfrom \"object.item.videoItem.movie\")",
                SONGS + FILMS,
            ),
        ] {
            assert_eq!(ask(&state, "Search", "0", criteria, 0, 1).await.1, matches, "{criteria}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
