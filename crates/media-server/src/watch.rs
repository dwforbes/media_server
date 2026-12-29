//! The web side of viewer profiles (see `profiles`): the "who's
//! watching?" page, the cookie that remembers the choice, the two
//! reports the player sends (where it left off, what it finished), the
//! seen tick on listings, and the fragments the pages show — continue
//! watching, up next, resume points.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Form, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{AppendHeaders, IntoResponse, Redirect, Response};
use media_db::queries::{files, tv};
use media_db::BrowseItem;
use rusqlite::Connection;

use crate::didl::xml_escape;
use crate::http::AppState;
use crate::objectid::ObjectId;
use crate::profiles::{self, Profile, WatchRow};
use crate::ui::{self, page_head, PAGE_CLOSE};

pub type States = HashMap<String, WatchRow>;

/// The profile this request belongs to: the cookie names one that still
/// exists.
pub fn current(state: &AppState, headers: &HeaderMap) -> Option<Profile> {
    let id = profiles::cookie_profile_id(headers)?;
    let conn = state.profiles.lock().unwrap_or_else(|e| e.into_inner());
    profiles::get(&conn, id).ok().flatten()
}

fn store(state: &AppState) -> std::sync::MutexGuard<'_, Connection> {
    state.profiles.lock().unwrap_or_else(|e| e.into_inner())
}

/// The profile's state for the trackable items among `items`.
pub fn states_for<'a>(
    state: &AppState,
    profile: &Profile,
    items: impl Iterator<Item = &'a BrowseItem>,
) -> States {
    let keys: Vec<String> = items.filter_map(profiles::item_key).collect();
    if keys.is_empty() {
        return States::new();
    }
    profiles::states(&store(state), profile.id, &keys).unwrap_or_else(|err| {
        tracing::warn!("watch states: {err:#}");
        States::new()
    })
}

/// Who is watching, at the end of the bar on every page: their initials
/// in their colour, linking to the picker to switch.
pub fn chip_html(profile: Option<&Profile>) -> String {
    match profile {
        Some(p) => format!(
            "<a class=\"me known\" href=\"/profiles\" style=\"background:{}\" title=\"Watching as {name} — switch profile\" \
             aria-label=\"Watching as {name} — switch profile\">{}</a>",
            tile_colour(&p.name),
            xml_escape(&initials(&p.name)),
            name = xml_escape(&p.name)
        ),
        None => "<a class=\"me\" href=\"/profiles\">Who's watching?</a>".to_string(),
    }
}

/// "12:34" / "1:02:03".
pub fn clock(ms: i64) -> String {
    let secs = ms / 1000;
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// What a row's state reads as beside a title: "12:34 left · 2 h ago",
/// "watched yesterday", or nothing.
pub fn note(row: &WatchRow) -> String {
    if row.in_progress() {
        let left = row
            .duration_ms
            .filter(|d| *d > row.position_ms)
            .map(|d| format!("{} left", clock(d - row.position_ms)))
            .unwrap_or_else(|| format!("at {}", clock(row.position_ms)));
        format!("{left} · {}", profiles::when(row.updated_at))
    } else if row.watched {
        format!("watched {}", profiles::when(row.updated_at))
    } else {
        String::new()
    }
}

/// The note as markup: with a position to forget, a small × follows it
/// (shown on hover; WATCH_SCRIPT asks, then posts /api/forget).
pub fn note_html(row: Option<&WatchRow>, file_id: i64) -> String {
    let text = row.map(note).unwrap_or_default();
    let forget = match row {
        Some(r) if r.in_progress() => format!(
            "<button type=\"button\" class=\"forget\" data-forget=\"{file_id}\" \
             title=\"Forget this position\" aria-label=\"Forget this position\">×</button>"
        ),
        _ => String::new(),
    };
    format!("<span class=\"wnote\">{text}{forget}</span>")
}

/// The seen tick and the note for one listing row. Empty without a
/// profile, and for music.
pub fn row_marks(item: &BrowseItem, states: Option<&States>) -> (String, String) {
    let Some(states) = states else { return (String::new(), String::new()) };
    let Some(key) = profiles::item_key(item) else { return (String::new(), String::new()) };
    let row = states.get(&key);
    let checked = if row.is_some_and(|r| r.watched) { " checked" } else { "" };
    let tick = format!(
        "<input type=\"checkbox\" data-seen=\"{}\" title=\"Seen\" aria-label=\"Seen\"{checked}>",
        item.file_id
    );
    (tick, note_html(row, item.file_id))
}

/// The seen tick and note among a detail page's buttons.
pub fn detail_marks(detail: &files::ItemDetail, state: &AppState, profile: Option<&Profile>) -> String {
    let (Some(profile), Some(key)) = (profile, profiles::detail_key(detail)) else {
        return String::new();
    };
    let row = profiles::one(&store(state), profile.id, &key).ok().flatten();
    let checked = if row.as_ref().is_some_and(|r| r.watched) { " checked" } else { "" };
    format!(
        "<span class=\"marks\" data-watch><label class=\"btn\"><input type=\"checkbox\" data-seen=\"{}\"{checked}> Seen</label>{}</span>",
        detail.file_id,
        note_html(row.as_ref(), detail.file_id)
    )
}

/// Where the player should pick up, in whole seconds, when the profile
/// left this program part-way (the trivial first seconds don't count).
pub fn resume_secs(detail: &files::ItemDetail, state: &AppState, profile: Option<&Profile>) -> Option<i64> {
    let (profile, key) = (profile?, profiles::detail_key(detail)?);
    let row = profiles::one(&store(state), profile.id, &key).ok().flatten()?;
    (row.position_ms > 9000).then_some(row.position_ms / 1000)
}

/// Episodes in series order with the profile's rows: the one to pick up
/// (part-way through), else the first unseen after the last one seen.
fn up_next(episodes: &[BrowseItem], rows: &States) -> Option<(BrowseItem, Option<WatchRow>)> {
    let keyed: Vec<(Option<String>, &BrowseItem)> =
        episodes.iter().map(|e| (profiles::item_key(e), e)).collect();
    let (latest_idx, latest) = keyed
        .iter()
        .enumerate()
        .filter_map(|(i, (k, _))| rows.get(k.as_ref()?).map(|r| (i, r)))
        .max_by_key(|(_, r)| r.updated_at)?;
    if latest.in_progress() {
        return Some((keyed[latest_idx].1.clone(), Some(latest.clone())));
    }
    keyed[latest_idx + 1..]
        .iter()
        .find(|(k, _)| !k.as_ref().and_then(|k| rows.get(k)).is_some_and(|r| r.watched))
        .map(|(_, e)| ((*e).clone(), None))
}

/// The episode a series (or season) page's Play button starts: where the
/// profile is in it, else the first. With it, the row of one left
/// part-way.
pub fn pick_up(
    state: &AppState,
    profile: Option<&Profile>,
    episodes: &[BrowseItem],
) -> Option<(BrowseItem, Option<WatchRow>)> {
    profile
        .and_then(|p| up_next(episodes, &states_for(state, p, episodes.iter())))
        .or_else(|| episodes.first().map(|e| (e.clone(), None)))
}

/// One entry of the continue-watching gallery.
struct Continue {
    item: BrowseItem,
    /// The row behind it — None for an "up next" episode, which has
    /// none of its own yet.
    row: Option<WatchRow>,
}

/// The continue-watching gallery: programs left part-way, and the
/// episode after each series' latest finished one, latest activity
/// first — narrowed to what lies under `scope` (the container the page
/// shows), so a franchise page lists only its franchises' films and a
/// season page only its episodes, and capped at `show` entries after
/// that narrowing, so every level gets its own most recent few.
/// Dismissed entries stay off until the program is played again.
pub fn continue_html(
    state: &AppState,
    catalog: &Connection,
    profile: &Profile,
    scope: &ObjectId,
    recent_count: usize,
    show: usize,
) -> String {
    // Every file under the scope — each item's own and its merged
    // renditions', since an entry may name any copy. The root is
    // everything.
    let in_scope: Option<std::collections::HashSet<i64>> = match scope {
        ObjectId::Root => None,
        _ => {
            let mut seen = std::collections::HashSet::new();
            let mut all = Vec::new();
            if let Err(err) = crate::http::flatten_items(catalog, scope, recent_count, 5, &mut seen, &mut all) {
                tracing::warn!("continue watching: flattening scope: {err:#}");
            }
            Some(
                all.iter()
                    .flat_map(|i| std::iter::once(i.file_id).chain(i.renditions.iter().map(|r| r.file_id)))
                    .collect(),
            )
        }
    };
    let admits = |item: &BrowseItem| in_scope.as_ref().is_none_or(|set| set.contains(&item.file_id));

    // Candidates come from the latest activity; out-of-scope rows are
    // passed over, so the window is wider than the gallery.
    let recent = profiles::recent(&store(state), profile.id, show.saturating_mul(8).max(60)).unwrap_or_default();
    let mut entries: Vec<Continue> = Vec::new();
    let mut series_done: Vec<String> = Vec::new();
    for row in recent {
        if entries.len() >= show {
            break;
        }
        // A vanished file drops out; a remuxed one still finds its row
        // by key, but the play link needs a current file.
        let Ok(Some(item)) = files::browse_item(catalog, row.file_id) else { continue };
        if let Some(series) = item.series.clone().filter(|_| item.kind == media_db::MediaKind::Tv) {
            // The series' latest row decides for the whole series (this
            // is it: rows come latest-first), dismissed included.
            let folded = series.to_lowercase();
            if series_done.contains(&folded) {
                continue;
            }
            series_done.push(folded);
            if row.dismissed {
                continue;
            }
            let rows = profiles::series_rows(&store(state), profile.id, &series)
                .unwrap_or_default()
                .into_iter()
                .map(|r| (r.key.clone(), r))
                .collect::<States>();
            let episodes = tv::series_episodes(catalog, &series).unwrap_or_default();
            if let Some((episode, row)) = up_next(&episodes, &rows) {
                if admits(&episode) {
                    entries.push(Continue { item: episode, row });
                }
            }
        } else if row.in_progress() && !row.dismissed && admits(&item) {
            entries.push(Continue { item, row: Some(row) });
        }
    }
    if entries.is_empty() {
        return String::new();
    }
    // A <details>, open as served: the heading is its summary, so the
    // section folds away (a long gallery is a lot of scrolling on a
    // phone) with no script at all; CONTINUE_SCRIPT, right behind it,
    // only remembers the choice per browser. The count tells a folded
    // section's size.
    let mut html = format!(
        "<details id=\"continue\" class=\"cont\" open><summary><h2>Continue watching</h2> \
         <span class=\"n\">({})</span></summary><div class=\"strip\">",
        entries.len()
    );
    for entry in &entries {
        html.push_str(&continue_tile(entry));
    }
    html.push_str("</div></details>");
    html.push_str(CONTINUE_SCRIPT);
    html
}

/// Remembers whether the continue-watching section is folded, per
/// browser. It sits immediately after the section rather than with the
/// page's other scripts at the end of the body: on a long listing the
/// browser paints before it has parsed that far, and a remembered fold
/// would show as the gallery flashing open and shut.
pub const CONTINUE_SCRIPT: &str = r#"<script>
(function () {
  var d = document.getElementById('continue');
  if (!d) return;
  try { if (localStorage.getItem('continue-folded') === '1') d.open = false; } catch (e) {}
  d.addEventListener('toggle', function () {
    try { localStorage.setItem('continue-folded', d.open ? '0' : '1'); } catch (e) {}
  });
})();
</script>"#;

/// A gallery entry's tile, captioned with the episode and where it stands.
fn continue_tile(entry: &Continue) -> String {
    let item = &entry.item;
    let (name, episode) = match (item.kind, item.season, item.episode) {
        (media_db::MediaKind::Tv, Some(season), Some(episode)) => {
            let code = format!("S{season:02}E{episode:02}");
            (format!("{} {code}", item.series.as_deref().unwrap_or(&item.title)), code)
        }
        (media_db::MediaKind::Tv, _, _) => {
            (format!("{} {}", item.series.as_deref().unwrap_or_default(), item.title), item.title.clone())
        }
        _ => (item.title.clone(), String::new()),
    };
    let standing = entry.row.as_ref().map(note).unwrap_or_else(|| "up next".to_string());
    let caption = if episode.is_empty() { standing } else { format!("{episode} · {standing}") };
    ui::continue_tile(item, &name, &caption, entry.row.as_ref())
}

const PALETTE: [&str; 8] = [
    "#c0392b", "#2980b9", "#27ae60", "#8e44ad", "#d35400", "#16a085", "#7f8c8d", "#c2185b",
];

fn tile_colour(name: &str) -> &'static str {
    let h = name.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    PALETTE[(h % PALETTE.len() as u32) as usize]
}

fn initials(name: &str) -> String {
    name.split_whitespace()
        .take(2)
        .filter_map(|w| w.chars().next())
        .flat_map(|c| c.to_uppercase())
        .collect()
}

/// The home page's picker, for a visitor without a profile.
pub fn home_picker_html(state: &AppState) -> String {
    let list = profiles::list(&store(state)).unwrap_or_default();
    format!(
        "<section><h2>Who's watching?</h2>{}</section>",
        picker_html(&list, None, false, state.max_profiles)
    )
}

/// The tiles: one per profile (a click chooses it), plus "add". With
/// `manage`, each tile carries a remove button as well.
pub fn picker_html(profiles: &[Profile], current: Option<i64>, manage: bool, max: usize) -> String {
    let mut html = String::from("<div class=\"people\">");
    for p in profiles {
        let cls = if current == Some(p.id) { "face current" } else { "face" };
        html.push_str(&format!(
            "<form method=\"post\" action=\"/profiles/select\"><input type=\"hidden\" name=\"id\" value=\"{id}\">\
             <button class=\"{cls}\" style=\"background:{colour}\" title=\"Watch as {name}\">{ini}</button>\
             <span>{name}</span>{remove}</form>",
            id = p.id,
            colour = tile_colour(&p.name),
            ini = xml_escape(&initials(&p.name)),
            name = xml_escape(&p.name),
            remove = if manage {
                format!(
                    "<button class=\"plain danger\" formaction=\"/profiles/delete\">Remove {}…</button>",
                    xml_escape(&p.name)
                )
            } else {
                String::new()
            }
        ));
    }
    if profiles.len() < max {
        html.push_str(
            "<form method=\"post\" action=\"/profiles/add\">\
             <button class=\"face add\" title=\"Add a profile\">+</button>\
             <input class=\"field\" name=\"name\" maxlength=\"40\" placeholder=\"New name\" required aria-label=\"New profile name\">\
             </form>",
        );
    }
    html.push_str("</div>");
    if profiles.len() >= max {
        html.push_str(&format!(
            "<p class=\"quiet\">Profile limit reached ({max}); remove one to add another.</p>"
        ));
    }
    html
}

#[derive(serde::Deserialize)]
pub struct PickerQuery {
    #[serde(default)]
    manage: Option<String>,
}

/// The bar for the pages here, which sit under no tab.
async fn bar(state: &AppState, profile: Option<&Profile>) -> String {
    let conn = state.db.lock().await;
    ui::bar(&conn, ui::Tab::None, (&ObjectId::Root, "", ""), profile)
}

async fn picker_page(state: &AppState, headers: &HeaderMap, manage: bool, error: Option<&str>) -> Response {
    let current = current(state, headers);
    let bar = bar(state, current.as_ref()).await;
    let list = profiles::list(&store(state)).unwrap_or_default();
    let error = error
        .map(|e| format!("<p class=\"err\">{}</p>", xml_escape(e)))
        .unwrap_or_default();
    let intro = if list.is_empty() {
        "<p>Add a name to keep track of what you've watched and where you left off. \
         No password — this is a household server.</p>"
    } else {
        "<p>Pick yourself to keep track of what you've watched and where you left off.</p>"
    };
    let manage_link = if manage {
        "<p><a href=\"/profiles\">Done removing</a></p>".to_string()
    } else if list.is_empty() {
        String::new()
    } else {
        "<p><a href=\"/profiles?manage=1\">Remove a profile…</a></p>".to_string()
    };
    let signed_in = current
        .as_ref()
        .map(|p| {
            format!(
                "<form method=\"post\" action=\"/profiles/leave\" class=\"quiet\">\
                 Watching as <strong>{}</strong>. <button class=\"plain\">Forget on this browser</button></form>",
                xml_escape(&p.name)
            )
        })
        .unwrap_or_default();
    let head = page_head("Who's watching?", "");
    let html = format!(
        "{head}<body>{bar}<main>\
         <h1>Who's watching?</h1>{intro}{error}{}{manage_link}{signed_in}</main>{PAGE_CLOSE}",
        picker_html(&list, current.as_ref().map(|p| p.id), manage, state.max_profiles)
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

pub async fn profiles_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<PickerQuery>,
) -> Response {
    picker_page(&state, &headers, q.manage.is_some(), None).await
}

#[derive(serde::Deserialize)]
pub struct IdForm {
    id: i64,
    /// Typed on the confirmation page ("remove"); absent from the tile.
    #[serde(default)]
    confirm: Option<String>,
}

/// The word the confirmation page asks for.
const REMOVE_WORD: &str = "remove";

fn remove_page(bar: &str, p: &Profile, wrong_word: bool) -> Response {
    let head = page_head("Remove profile?", "");
    let note = if wrong_word {
        format!("<p class=\"err\">Type <strong>{REMOVE_WORD}</strong> to confirm.</p>")
    } else {
        String::new()
    };
    let html = format!(
        "{head}<body>{bar}<main><p class=\"crumb\"><a href=\"/profiles\">← Back</a></p>\
         <h1>Remove {name}?</h1>\
         <p>Everything this profile has watched — seen ticks, where each program \
         was left — goes with it. This cannot be undone.</p>{note}\
         <form method=\"post\" action=\"/profiles/delete\" id=\"remove\">\
         <input type=\"hidden\" name=\"id\" value=\"{id}\">\
         <p><label>Type <strong>{REMOVE_WORD}</strong> to confirm: \
         <input class=\"field\" name=\"confirm\" autocomplete=\"off\" autocapitalize=\"none\" spellcheck=\"false\" \
          autofocus></label></p>\
         <p><button class=\"plain danger\" disabled>Yes, remove {name}</button> \
         &nbsp; <a href=\"/profiles\">Keep it</a></p></form></main>\
         {REMOVE_SCRIPT}{PAGE_CLOSE}",
        name = xml_escape(&p.name),
        id = p.id
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

/// The removal page's button wakes only once the word is typed.
pub const REMOVE_SCRIPT: &str = r#"<script>
(function () {
  var form = document.getElementById('remove');
  if (!form) return;
  var word = form.querySelector('input[name=confirm]'), button = form.querySelector('button');
  function sync() { button.disabled = word.value.trim().toLowerCase() !== 'remove'; }
  word.addEventListener('input', sync);
  sync();
})();
</script>"#;

#[derive(serde::Deserialize)]
pub struct NameForm {
    name: String,
}

fn with_cookie(id: Option<i64>, to: &str) -> Response {
    (
        AppendHeaders([(header::SET_COOKIE, profiles::set_cookie(id))]),
        Redirect::to(to),
    )
        .into_response()
}

pub async fn select(State(state): State<Arc<AppState>>, Form(form): Form<IdForm>) -> Response {
    match profiles::get(&store(&state), form.id) {
        Ok(Some(p)) => with_cookie(Some(p.id), "/"),
        _ => Redirect::to("/profiles").into_response(),
    }
}

pub async fn add(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<NameForm>,
) -> Response {
    if let Err(res) = state.write_limit.admit(profiles::cookie_profile_id(&headers)) {
        return *res;
    }
    let added = {
        let conn = store(&state);
        let count = profiles::list(&conn).map(|l| l.len()).unwrap_or(usize::MAX);
        if count >= state.max_profiles {
            Err(anyhow::anyhow!(
                "The profile limit ({}) is reached; remove one to add another.",
                state.max_profiles
            ))
        } else {
            profiles::add(&conn, &form.name)
        }
    };
    match added {
        Ok(id) => with_cookie(Some(id), "/"),
        Err(err) => picker_page(&state, &headers, false, Some(&err.to_string())).await,
    }
}

/// Removing a profile takes two steps: the tile's button lands here
/// without `confirm` and gets a page asking for the word "remove"; that
/// page's form posts back with what was typed, and only the word
/// itself goes through — the page's disabled button is convenience,
/// this check is the guard.
pub async fn delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<IdForm>,
) -> Response {
    let typed_word = form
        .confirm
        .as_deref()
        .is_some_and(|w| w.trim().eq_ignore_ascii_case(REMOVE_WORD));
    if !typed_word {
        let Ok(Some(p)) = profiles::get(&store(&state), form.id) else {
            return Redirect::to("/profiles").into_response();
        };
        let bar = bar(&state, current(&state, &headers).as_ref()).await;
        return remove_page(&bar, &p, form.confirm.is_some());
    }
    if let Err(err) = profiles::delete(&store(&state), form.id) {
        tracing::warn!("deleting profile {}: {err:#}", form.id);
    }
    // Removing oneself signs out as well.
    if profiles::cookie_profile_id(&headers) == Some(form.id) {
        return with_cookie(None, "/profiles");
    }
    Redirect::to("/profiles").into_response()
}

pub async fn leave() -> Response {
    with_cookie(None, "/profiles")
}

/// What the player sends: the position on the way out of a program
/// ("leave") and once a minute while playing ("tick"); "ended" at its
/// end. Seconds, as the video element counts them.
#[derive(serde::Deserialize)]
struct WatchReport {
    id: i64,
    #[serde(default)]
    event: String,
    #[serde(default)]
    position: f64,
    #[serde(default)]
    duration: Option<f64>,
}

/// POST /api/watch — a beacon, so the body is read as text and answered
/// with nothing. Without a profile there is nothing to record.
pub async fn api_watch(State(state): State<Arc<AppState>>, headers: HeaderMap, body: String) -> Response {
    let claimed = profiles::cookie_profile_id(&headers);
    if let Err(res) = state.write_limit.admit(claimed) {
        return *res;
    }
    let Some(profile) = current(&state, &headers) else { return StatusCode::NO_CONTENT.into_response() };
    let Ok(report) = serde_json::from_str::<WatchReport>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !report.position.is_finite() || report.position < 0.0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let detail = {
        let conn = state.db.lock().await;
        files::detail(&conn, report.id)
    };
    let Ok(Some(detail)) = detail else { return StatusCode::NOT_FOUND.into_response() };
    let Some(key) = profiles::detail_key(&detail) else { return StatusCode::NO_CONTENT.into_response() };
    let duration_ms = report
        .duration
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|d| (d * 1000.0) as i64)
        .or(detail.duration_ms);
    let position_ms = (report.position * 1000.0) as i64;
    let conn = store(&state);
    let result = if report.event == "ended" {
        profiles::set_finished(&conn, profile.id, &key, detail.file_id, duration_ms)
    } else {
        profiles::set_position(&conn, profile.id, &key, detail.file_id, position_ms, duration_ms)
    };
    if let Err(err) = result {
        tracing::warn!("recording watch state for {}: {err:#}", detail.file_id);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// One program in a profile's state, as GET /api/watch gives it. Times
/// are seconds, as the reports take them.
#[derive(serde::Serialize)]
struct ProgramState<'a> {
    /// Every file that is this program, by the ids the catalog lists
    /// them under now: another system may hold any of its copies.
    items: &'a [i64],
    kind: &'static str,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    year: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    series: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    season: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    episode: Option<i64>,
    /// 0 when there is nothing to resume.
    position: f64,
    duration: Option<f64>,
    seen: bool,
    dismissed: bool,
    updated_at: i64,
}

/// Every program in the catalog by the key its watch rows go by, with
/// the ids of all its copies.
type Programs = HashMap<String, (BrowseItem, Vec<i64>)>;

fn programs(items: impl Iterator<Item = BrowseItem>) -> Programs {
    let mut out = Programs::new();
    for item in items {
        let Some(key) = profiles::item_key(&item) else { continue };
        let ids: Vec<i64> = std::iter::once(item.file_id).chain(item.renditions.iter().map(|r| r.file_id)).collect();
        out.entry(key).or_insert_with(|| (item, Vec::new())).1.extend(ids);
    }
    out
}

/// A profile's rows with the programs they are about. A row whose program
/// has left the library has nothing to be matched to, and is passed over.
fn program_states<'a>(rows: &[WatchRow], programs: &'a Programs) -> Vec<ProgramState<'a>> {
    rows.iter()
        .filter_map(|row| {
            let (item, ids) = programs.get(&row.key)?;
            Some(ProgramState {
                items: ids,
                kind: item.kind.as_str(),
                title: &item.title,
                year: item.year,
                series: item.series.as_deref(),
                season: item.season,
                episode: item.episode,
                position: row.position_ms as f64 / 1000.0,
                duration: row.duration_ms.map(|d| d as f64 / 1000.0),
                seen: row.watched,
                dismissed: row.dismissed,
                updated_at: row.updated_at,
            })
        })
        .collect()
}

#[derive(serde::Deserialize)]
pub struct StateQuery {
    #[serde(default)]
    profile: Option<i64>,
}

/// GET /api/watch — every profile (or the one asked for) with all it has
/// watched, latest first, for another system to keep in step with. Always
/// the whole state: forgetting a position deletes its row, so a list of
/// changes could not say so. `now` is this server's clock, which
/// `updated_at` is by.
pub async fn api_watch_state(State(state): State<Arc<AppState>>, Query(q): Query<StateQuery>) -> Response {
    let catalog = {
        let conn = state.db.lock().await;
        media_db::queries::movies::all_movies(&conn)
            .and_then(|films| Ok(programs(films.into_iter().chain(tv::all_episodes(&conn)?))))
    };
    let answer = catalog.and_then(|programs| {
        let conn = store(&state);
        let mut people = Vec::new();
        for p in profiles::list(&conn)? {
            if q.profile.is_none_or(|id| id == p.id) {
                let rows = profiles::recent(&conn, p.id, i64::MAX as usize)?;
                people.push(serde_json::json!({
                    "id": p.id, "name": p.name, "watch": program_states(&rows, &programs)
                }));
            }
        }
        Ok(serde_json::json!({ "now": profiles::now(), "profiles": people }))
    });
    match answer {
        Ok(json) => (
            [(header::CONTENT_TYPE, "application/json; charset=utf-8"), (header::CACHE_CONTROL, "no-store")],
            json.to_string(),
        )
            .into_response(),
        Err(err) => {
            tracing::warn!("listing watch state: {err:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct SeenReport {
    id: i64,
    seen: bool,
}

/// POST /api/seen — the tick on a listing. Answers with the note to show.
pub async fn api_seen(State(state): State<Arc<AppState>>, headers: HeaderMap, body: String) -> Response {
    if let Err(res) = state.write_limit.admit(profiles::cookie_profile_id(&headers)) {
        return *res;
    }
    let Some(profile) = current(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "choose a profile first").into_response();
    };
    let Ok(report) = serde_json::from_str::<SeenReport>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let detail = {
        let conn = state.db.lock().await;
        files::detail(&conn, report.id)
    };
    let Ok(Some(detail)) = detail else { return StatusCode::NOT_FOUND.into_response() };
    let Some(key) = profiles::detail_key(&detail) else { return StatusCode::BAD_REQUEST.into_response() };
    let conn = store(&state);
    if let Err(err) = profiles::set_seen(&conn, profile.id, &key, detail.file_id, report.seen) {
        tracing::warn!("recording seen for {}: {err:#}", detail.file_id);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let note = profiles::one(&conn, profile.id, &key)
        .ok()
        .flatten()
        .map(|r| note(&r))
        .unwrap_or_default();
    let json = serde_json::json!({ "seen": report.seen, "note": note });
    ([(header::CONTENT_TYPE, "application/json")], json.to_string()).into_response()
}

#[derive(serde::Deserialize)]
struct ForgetReport {
    id: i64,
}

/// POST /api/forget — drop the stored position for this program (a
/// spot check is not a viewing); the seen tick, if any, stays. Answers
/// with the note to show.
pub async fn api_forget(State(state): State<Arc<AppState>>, headers: HeaderMap, body: String) -> Response {
    if let Err(res) = state.write_limit.admit(profiles::cookie_profile_id(&headers)) {
        return *res;
    }
    let Some(profile) = current(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "choose a profile first").into_response();
    };
    let Ok(report) = serde_json::from_str::<ForgetReport>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let detail = {
        let conn = state.db.lock().await;
        files::detail(&conn, report.id)
    };
    let Ok(Some(detail)) = detail else { return StatusCode::NOT_FOUND.into_response() };
    let Some(key) = profiles::detail_key(&detail) else { return StatusCode::BAD_REQUEST.into_response() };
    let conn = store(&state);
    if let Err(err) = profiles::forget_position(&conn, profile.id, &key) {
        tracing::warn!("forgetting the position of {}: {err:#}", detail.file_id);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let note = profiles::one(&conn, profile.id, &key).ok().flatten().map(|r| note(&r)).unwrap_or_default();
    let json = serde_json::json!({ "note": note });
    ([(header::CONTENT_TYPE, "application/json")], json.to_string()).into_response()
}

#[derive(serde::Deserialize)]
struct DismissReport {
    id: i64,
}

/// POST /api/dismiss — take the gallery entry for this file off the
/// continue-watching list and forget where it was left: for a series,
/// every episode's row (the entry hangs off whichever is latest); for a
/// movie, its own.
pub async fn api_dismiss(State(state): State<Arc<AppState>>, headers: HeaderMap, body: String) -> Response {
    if let Err(res) = state.write_limit.admit(profiles::cookie_profile_id(&headers)) {
        return *res;
    }
    let Some(profile) = current(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "choose a profile first").into_response();
    };
    let Ok(report) = serde_json::from_str::<DismissReport>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let detail = {
        let conn = state.db.lock().await;
        files::detail(&conn, report.id)
    };
    let Ok(Some(detail)) = detail else { return StatusCode::NOT_FOUND.into_response() };
    let Some(key) = profiles::detail_key(&detail) else { return StatusCode::BAD_REQUEST.into_response() };
    let conn = store(&state);
    let result = match detail.series.as_deref().filter(|_| detail.kind == media_db::MediaKind::Tv) {
        Some(series) => profiles::dismiss_series(&conn, profile.id, series),
        None => profiles::dismiss(&conn, profile.id, &key),
    };
    if let Err(err) = result {
        tracing::warn!("dismissing {key}: {err:#}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// A token bucket: `capacity` calls at once, refilling at `per_sec`.
struct Bucket {
    tokens: f64,
    last: std::time::Instant,
}

impl Bucket {
    fn take(&mut self, capacity: f64, per_sec: f64, now: std::time::Instant) -> bool {
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * per_sec).min(capacity);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Throttle on the endpoints that write profile state — the player's
/// position reports, the seen tick, adding a profile. Real use is a
/// report a minute per player plus the odd tick; the buckets are sized
/// well above that and far below what would trouble SQLite. Keyed on
/// the profile the request claims (the cookie, unverified — the point
/// is to bound work before any lookup), with a global bucket over all
/// of them, and the key table bounded so a spray of made-up ids cannot
/// grow it without limit.
#[derive(Default)]
pub struct WriteLimit {
    inner: std::sync::Mutex<LimitState>,
}

#[derive(Default)]
struct LimitState {
    per_key: HashMap<Option<i64>, Bucket>,
    global: Option<Bucket>,
}

/// Per claimed profile: 60 writes in hand, refilling one every 2 s.
const KEY_BURST: f64 = 60.0;
const KEY_PER_SEC: f64 = 0.5;
/// Over everything: 600 in hand, refilling 10 a second.
const GLOBAL_BURST: f64 = 600.0;
const GLOBAL_PER_SEC: f64 = 10.0;
/// Distinct claimed ids remembered at once.
const MAX_KEYS: usize = 1024;

impl WriteLimit {
    /// Admit the call, or the 429 to answer with.
    pub fn admit(&self, key: Option<i64>) -> Result<(), Box<Response>> {
        let now = std::time::Instant::now();
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ok_global = st
            .global
            .get_or_insert(Bucket { tokens: GLOBAL_BURST, last: now })
            .take(GLOBAL_BURST, GLOBAL_PER_SEC, now);
        if st.per_key.len() >= MAX_KEYS && !st.per_key.contains_key(&key) {
            // Drop the stalest entries rather than refuse new keys.
            let mut stale: Vec<(Option<i64>, std::time::Instant)> =
                st.per_key.iter().map(|(k, b)| (*k, b.last)).collect();
            stale.sort_by_key(|(_, last)| *last);
            for (k, _) in stale.into_iter().take(MAX_KEYS / 4) {
                st.per_key.remove(&k);
            }
        }
        let ok_key = st
            .per_key
            .entry(key)
            .or_insert_with(|| Bucket { tokens: KEY_BURST, last: now })
            .take(KEY_BURST, KEY_PER_SEC, now);
        if ok_global && ok_key {
            Ok(())
        } else {
            Err(Box::new(
                (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "10")], "slow down")
                    .into_response(),
            ))
        }
    }
}

/// The seen ticks on listings and detail pages: a change asks first
/// (a tick is a click away from a stray tap, and unticking forgets the
/// position), then posts to /api/seen and the note beside the title
/// follows the answer. And the
/// continue-watching gallery's remove: the × on a cover, or a right
/// click (long press) on it for a one-item menu; either asks first,
/// then posts to /api/dismiss and drops the cover, and the section with
/// the last one. Every question is asked through the page's own
/// <dialog> (built on first use), not window.confirm: the browser's
/// dialog is a sheet that, on Safari and iPads, can swallow a click or
/// two before it answers, and it cannot be styled or extended.
pub const WATCH_SCRIPT: &str = r#"<script>
(function () {
  // The question box: one <dialog> for the page, made when first needed.
  // Resolves true for the action button, false for Cancel, Escape or a
  // click on the backdrop. The action button starts focused, so Enter
  // says yes as the browser's own dialog would.
  var box = null;
  function ask(question, action) {
    if (!box) {
      box = document.createElement('dialog');
      box.id = 'ask';
      var form = document.createElement('form');
      form.method = 'dialog';
      var q = document.createElement('p');
      var acts = document.createElement('div');
      acts.className = 'acts';
      var no = document.createElement('button');
      no.type = 'submit'; no.value = ''; no.textContent = 'Cancel';
      var yes = document.createElement('button');
      yes.type = 'submit'; yes.value = 'yes'; yes.className = 'ok';
      acts.appendChild(no); acts.appendChild(yes);
      form.appendChild(q); form.appendChild(acts);
      box.appendChild(form);
      box.addEventListener('click', function (e) { if (e.target === box) box.close(''); });
      document.body.appendChild(box);
    }
    return new Promise(function (resolve) {
      box.querySelector('p').textContent = question;
      box.querySelector('button.ok').textContent = action;
      box.returnValue = '';
      box.onclose = function () { resolve(box.returnValue === 'yes'); };
      box.showModal();
      box.querySelector('button.ok').focus();
    });
  }
  // Both removal paths ask first: a cover is easy to hit by accident,
  // and the entry only comes back by playing the program again.
  function dismiss(cover) {
    var name = cover.dataset.name || 'this';
    ask('Remove ' + name + ' from Continue watching? Its position is forgotten too.', 'Remove').then(function (yes) {
      if (!yes) return;
      var id = parseInt(cover.dataset.dismiss, 10);
      return fetch('/api/dismiss', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ id: id })
      }).then(function (r) {
        if (!r.ok) throw 0;
        var strip = cover.parentNode;
        cover.remove();
        // The section goes with its last cover; else its count follows.
        var section = document.getElementById('continue');
        var left = strip ? strip.querySelectorAll('[data-dismiss]').length : 0;
        if (!left) {
          if (section) section.remove();
          else if (strip) strip.remove();
        } else if (section) {
          var n = section.querySelector('summary .n');
          if (n) n.textContent = '(' + left + ')';
        }
      });
    }).catch(function () {});
  }
  // Capture phase, stopping there: nothing else on the page has any
  // business with this click.
  document.addEventListener('click', function (e) {
    var btn = e.target && e.target.closest ? e.target.closest('button.dismiss') : null;
    if (!btn) return;
    e.preventDefault();
    e.stopPropagation();
    var cover = btn.closest('[data-dismiss]');
    if (cover) dismiss(cover);
  }, true);
  // The × on a "12:34 left" note: forget that position (a spot check is
  // not a viewing). The note re-renders from the answer — empty, or the
  // seen tick's own wording — and the × goes with the position.
  document.addEventListener('click', function (e) {
    var btn = e.target && e.target.closest ? e.target.closest('button.forget') : null;
    if (!btn) return;
    e.preventDefault();
    e.stopPropagation();
    var holder = btn.closest('[data-watch]');
    var named = (holder && holder.querySelector('a[href^="/item/"]')) || document.querySelector('h1');
    var name = named ? named.textContent.trim() : 'this';
    var note = btn.closest('.wnote');
    ask('Forget where ' + name + ' was left? It starts from the beginning next time.', 'Forget').then(function (yes) {
      if (!yes) return;
      btn.disabled = true;
      return fetch('/api/forget', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ id: parseInt(btn.dataset.forget, 10) })
      }).then(function (r) {
        if (!r.ok) throw 0;
        return r.json();
      }).then(function (j) {
        if (note) note.textContent = j.note || '';
      });
    }).catch(function () {
      btn.disabled = false;
    });
  }, true);
  var menu = null, menuFor = null;
  function closeMenu() {
    if (menu) { menu.remove(); menu = null; menuFor = null; }
  }
  document.addEventListener('contextmenu', function (e) {
    var cover = e.target && e.target.closest ? e.target.closest('[data-dismiss]') : null;
    if (!cover) { closeMenu(); return; }
    e.preventDefault();
    closeMenu();
    menuFor = cover;
    menu = document.createElement('div');
    menu.id = 'cmenu';
    var b = document.createElement('button');
    b.type = 'button';
    b.textContent = 'Remove from Continue watching';
    b.addEventListener('click', function () { var c = menuFor; closeMenu(); if (c) dismiss(c); });
    menu.appendChild(b);
    document.body.appendChild(menu);
    var x = Math.min(e.clientX, innerWidth - menu.offsetWidth - 8);
    var y = Math.min(e.clientY, innerHeight - menu.offsetHeight - 8);
    menu.style.left = Math.max(0, x) + 'px';
    menu.style.top = Math.max(0, y) + 'px';
    b.focus();
  });
  document.addEventListener('click', function (e) {
    if (menu && !menu.contains(e.target)) closeMenu();
  });
  document.addEventListener('keydown', function (e) {
    if (e.key === 'Escape') closeMenu();
  });
  document.addEventListener('change', function (e) {
    var tick = e.target;
    if (!tick || !tick.matches || !tick.matches('input[data-seen]')) return;
    var holder = tick.closest('[data-watch]');
    var note = holder ? holder.querySelector('.wnote') : null;
    var seen = tick.checked;
    // The program's name: the row's link, or the detail page's heading.
    var named = (holder && holder.querySelector('a[href^="/item/"]')) || document.querySelector('h1');
    var name = named ? named.textContent.trim() : 'this';
    ask((seen ? 'Mark ' : 'Unmark ') + name + ' as seen?' + (seen ? '' : ' Its position is forgotten too.'),
        seen ? 'Mark seen' : 'Unmark').then(function (yes) {
      if (!yes) throw 0;
      tick.disabled = true;
      return fetch('/api/seen', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ id: parseInt(tick.dataset.seen, 10), seen: seen })
      });
    }).then(function (r) {
      if (!r.ok) throw 0;
      return r.json();
    }).then(function (j) {
      if (note) note.textContent = j.note || '';
    }).catch(function () {
      tick.checked = !seen;
    }).then(function () {
      tick.disabled = false;
    });
  });
})();
</script>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use media_db::MediaKind;

    fn ep(id: i64, season: i64, episode: i64) -> BrowseItem {
        let mut e = BrowseItem::new(id, MediaKind::Tv, format!("Ep {episode}"), "video/mp4".into(), 1);
        e.series = Some("Show".into());
        e.season = Some(season);
        e.episode = Some(episode);
        e
    }

    fn row(key: &str, watched: bool, position_ms: i64, updated_at: i64) -> (String, WatchRow) {
        (
            key.to_string(),
            WatchRow { key: key.to_string(), file_id: 0, position_ms, duration_ms: Some(940_000), watched, updated_at, dismissed: false },
        )
    }

    #[test]
    fn up_next_resumes_or_advances_across_seasons() {
        let eps = vec![ep(1, 1, 1), ep(2, 1, 2), ep(3, 2, 1)];
        assert!(up_next(&eps, &States::new()).is_none());

        // Part-way through S01E02: pick it up.
        let rows: States = [row("tv|show|1|1", true, 0, 10), row("tv|show|1|2", false, 500, 20)].into();
        let (next, r) = up_next(&eps, &rows).unwrap();
        assert_eq!((next.file_id, r.is_some()), (2, true));
        // Rewatching a seen episode part-way is the same.
        let rows: States = [row("tv|show|1|1", true, 300, 30), row("tv|show|1|2", true, 0, 20)].into();
        let (next, r) = up_next(&eps, &rows).unwrap();
        assert_eq!((next.file_id, r.is_some()), (1, true));

        // Finished S01E02 last: the first unseen after it is S02E01.
        let rows: States = [row("tv|show|1|1", true, 0, 10), row("tv|show|1|2", true, 0, 20)].into();
        let (next, r) = up_next(&eps, &rows).unwrap();
        assert_eq!((next.file_id, r.is_none()), (3, true));

        // Everything after the latest is seen: nothing to offer.
        let rows: States = [row("tv|show|1|2", true, 0, 20), row("tv|show|2|1", true, 0, 5)].into();
        assert!(up_next(&eps, &rows).is_none());
    }

    #[test]
    fn program_states_name_every_copy_and_skip_what_has_gone() {
        // The same episode twice (two files), and one never watched.
        let mut copy = ep(9, 1, 1);
        copy.series = Some("SHOW".into());
        let programs = programs(vec![ep(1, 1, 1), copy, ep(2, 1, 2)].into_iter());
        let rows = [row("tv|show|1|1", false, 90_500, 20).1, row("tv|gone|1|1", true, 0, 10).1];
        let states = serde_json::to_value(program_states(&rows, &programs)).unwrap();
        assert_eq!(
            states,
            serde_json::json!([{
                "items": [1, 9], "kind": "tv", "title": "Ep 1", "series": "Show", "season": 1, "episode": 1,
                "position": 90.5, "duration": 940.0, "seen": false, "dismissed": false, "updated_at": 20
            }])
        );
    }

    #[test]
    fn notes_and_tiles() {
        let (_, r) = row("k", false, 90_000, profiles_now() - 30);
        assert_eq!(note(&r), "14:10 left · just now");
        let (_, r) = row("k", true, 0, profiles_now() - 30);
        assert_eq!(note(&r), "watched just now");
        assert_eq!(initials("dennis forbes"), "DF");
        assert_eq!(initials("Émile"), "É");
        assert_eq!(tile_colour("a"), tile_colour("a"));
    }

    #[test]
    fn write_limit_bursts_then_refills() {
        let limit = WriteLimit::default();
        for _ in 0..KEY_BURST as usize {
            assert!(limit.admit(Some(1)).is_ok());
        }
        assert!(limit.admit(Some(1)).is_err(), "the burst is spent");
        assert!(limit.admit(Some(2)).is_ok(), "another profile has its own bucket");
        // Refill is by the clock: wind one back by hand.
        let mut st = limit.inner.lock().unwrap();
        st.per_key.get_mut(&Some(1)).unwrap().last -= std::time::Duration::from_secs(4);
        drop(st);
        assert!(limit.admit(Some(1)).is_ok());
        assert!(limit.admit(Some(1)).is_ok());
        assert!(limit.admit(Some(1)).is_err());
        // A spray of made-up ids stays bounded.
        for id in 100..(100 + MAX_KEYS as i64 + 50) {
            let _ = limit.admit(Some(id));
        }
        assert!(limit.inner.lock().unwrap().per_key.len() <= MAX_KEYS);
    }

    fn profiles_now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }
}
