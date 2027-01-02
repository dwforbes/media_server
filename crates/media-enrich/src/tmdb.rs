use std::collections::HashMap;

use anyhow::{anyhow, bail, Context, Result};
use media_db::{Billing, CastMember};
use serde_json::Value;

const BASE: &str = "https://api.themoviedb.org/3";
const IMAGES: &str = "https://image.tmdb.org/t/p";

/// Seconds to wait before asking again after a failure that may pass.
const RETRY_WAITS: [u64; 2] = if cfg!(test) { [0, 0] } else { [2, 10] };

#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub name: String,
    /// Where TMDB has a photo of them.
    pub photo: Option<String>,
}

#[derive(Clone)]
pub struct MovieInfo {
    pub tmdb_id: i64,
    pub title: String,
    pub year: Option<i64>,
    pub plot: Option<String>,
    pub genres: Vec<String>,
    pub directors: Vec<Person>,
    pub poster_path: Option<String>,
    pub imdb_id: Option<String>,
    /// TMDB collection ("Harry Potter Collection") — franchise membership.
    pub collection: Option<String>,
    pub billing: Billing,
}

#[derive(Clone)]
pub struct SeriesInfo {
    pub tmdb_id: i64,
    pub name: String,
    pub poster_path: Option<String>,
    pub plot: Option<String>,
    pub imdb_id: Option<String>,
    /// First air date, ISO (YYYY-MM-DD).
    pub first_air_date: Option<String>,
    pub genres: Vec<String>,
    pub billing: Billing,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EpisodeInfo {
    pub title: String,
    pub overview: String,
    /// Air date, ISO (YYYY-MM-DD).
    pub aired: Option<String>,
}

/// One season of a series: its own overview plus every episode's
/// title, overview and air date keyed by episode number.
#[derive(Default)]
pub struct SeasonInfo {
    pub overview: Option<String>,
    pub episodes: HashMap<i64, EpisodeInfo>,
}

/// A TMDB date field as an ISO date, or nothing (TMDB sends "" for
/// unknown dates).
fn iso_date(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-')
        .map(str::to_string)
}

/// A text field, or nothing (TMDB sends "" for what it doesn't know).
fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// The names in a list of things that have one: genres, studios, networks.
fn names(v: &Value, key: &str) -> Vec<String> {
    v.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(|n| text(n, "name")).collect()
}

/// The entry for one country in a list with one for each.
fn for_country<'a>(list: Option<&'a Value>, country: &str) -> Option<&'a Value> {
    list?.as_array()?.iter().find(|r| r.get("iso_3166_1").and_then(Value::as_str) == Some(country))
}

/// A film's age certificate: the one of its cinema release where there is
/// one, as discs and streams often go unrated.
fn movie_certificate(details: &Value, country: &str) -> Option<String> {
    let releases = for_country(details.pointer("/release_dates/results"), country)?;
    releases
        .get("release_dates")?
        .as_array()?
        .iter()
        .filter_map(|r| Some((text(r, "certification")?, r.get("type").and_then(Value::as_i64))))
        .min_by_key(|(_, kind)| match kind {
            Some(3) => 0, // theatrical
            Some(2) => 1, // theatrical, limited
            _ => 2,
        })
        .map(|(certificate, _)| certificate)
}

/// The leads, in TMDB's order: a film's by billing, a series' by how many
/// episodes they are in (and there with a role for each part played).
fn cast(list: Option<&Value>) -> Vec<CastMember> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let role = text(p, "character").or_else(|| text(p.pointer("/roles/0")?, "character"));
            Some(CastMember { name: text(p, "name")?, role })
        })
        .take(Billing::MAX_CAST)
        .collect()
}

/// The directors among a film's credits.
fn directors(credits: Option<&Value>) -> Vec<Person> {
    credits
        .and_then(|c| c.get("crew"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| p.get("job").and_then(Value::as_str) == Some("Director"))
        .filter_map(|p| Some(Person { name: text(p, "name")?, photo: text(p, "profile_path") }))
        .collect()
}

fn first_studios(mut studios: Vec<String>) -> Vec<String> {
    studios.truncate(Billing::MAX_STUDIOS);
    studios
}

fn movie_billing(details: &Value, country: &str) -> Billing {
    Billing {
        tagline: text(details, "tagline"),
        certificate: movie_certificate(details, country),
        studios: first_studios(names(details, "production_companies")),
        cast: cast(details.pointer("/credits/cast")),
    }
}

fn series_billing(details: &Value, country: &str) -> Billing {
    Billing {
        tagline: text(details, "tagline"),
        certificate: for_country(details.pointer("/content_ratings/results"), country)
            .and_then(|r| text(r, "rating")),
        studios: first_studios(names(details, "networks")),
        cast: cast(details.pointer("/aggregate_credits/cast")),
    }
}

pub struct Tmdb {
    client: reqwest::blocking::Client,
    base: String,
    images: String,
    key: String,
    /// A TMDB "API Read Access Token" (v4, a JWT) goes in the Authorization
    /// header; a classic v3 key goes in the api_key query parameter.
    bearer: bool,
    /// Whose age certificates to take, as ISO 3166-1 has it: "US".
    country: String,
}

impl Tmdb {
    pub fn new(key: String, country: &str) -> Self {
        let bearer = key.starts_with("eyJ");
        Tmdb {
            client: reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .expect("building HTTP client"),
            base: BASE.to_string(),
            images: IMAGES.to_string(),
            key,
            bearer,
            country: country.trim().to_uppercase(),
        }
    }

    fn get(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        match self.get_opt(path, params)? {
            Some(json) => Ok(json),
            None => bail!("TMDB {path} returned 404 Not Found"),
        }
    }

    /// Like get, but a 404 is Ok(None) — the id-addressed endpoints use
    /// it to tell "no such movie" apart from a real failure. What may pass
    /// (a timeout, a busy server) is given two more chances: a library is
    /// hundreds of calls, and a failure ends the run.
    fn get_opt(&self, path: &str, params: &[(&str, &str)]) -> Result<Option<Value>> {
        for wait in RETRY_WAITS {
            match self.request(path, params) {
                Ok(answer) => return Ok(answer),
                Err((err, false)) => return Err(err),
                Err((err, true)) => tracing::warn!("{err:#}; trying again in {wait}s"),
            }
            std::thread::sleep(std::time::Duration::from_secs(wait));
        }
        self.request(path, params).map_err(|(err, _)| err)
    }

    /// One request; an error comes with whether it may pass.
    fn request(&self, path: &str, params: &[(&str, &str)]) -> Result<Option<Value>, (anyhow::Error, bool)> {
        let mut request = self.client.get(format!("{}{path}", self.base)).query(params);
        if self.bearer {
            request = request.bearer_auth(&self.key);
        } else {
            request = request.query(&[("api_key", self.key.as_str())]);
        }
        // without_url: reqwest's error text carries the request URL, and
        // with a v3 key that is the key itself, headed for the journal.
        let response = request
            .send()
            .map_err(reqwest::Error::without_url)
            .context("TMDB request failed")
            .map_err(|err| (err, true))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err((anyhow!("TMDB rejected the API key (401) — check TMDB_API_KEY"), false));
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            let busy = status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
            return Err((anyhow!("TMDB {path} returned {status}"), busy));
        }
        response
            .json()
            .map(Some)
            .map_err(reqwest::Error::without_url)
            .context("parsing TMDB response")
            .map_err(|err| (err, true))
    }

    /// Best match for (title, year). Search precision matters: TMDB's
    /// "year" parameter is loose (any regional release year), which can
    /// rank a sibling film first — Deathly Hallows Part 1, with 2011 home
    /// releases, outranked Part 2 for year=2011. So: strict
    /// primary_release_year first, loose year as fallback (filename years
    /// are sometimes regional). A filename year is never dropped: a
    /// year-less search for a remake's title returns the original (The
    /// Mummy 2026 -> The Mummy 1999), and a wrong identity is worse than
    /// none — an unmatched file is listed at the end and can be pinned.
    pub fn find_movie(&mut self, title: &str, year: Option<i64>) -> Result<Option<MovieInfo>> {
        let result = match year {
            Some(y) => match self.search(title, Some(("primary_release_year", y)))? {
                Some(hit) => Some(hit),
                None => self.search(title, Some(("year", y)))?,
            },
            None => self.search(title, None)?,
        };
        let Some(hit) = result else { return Ok(None) };
        let tmdb_id = hit.get("id").and_then(Value::as_i64).context("result missing id")?;
        self.movie_details(tmdb_id, title)
    }

    /// A movie by its TMDB id — for sidecars that pin the identity.
    /// None when TMDB has no such id (a typo in the pin).
    pub fn movie_by_id(&self, tmdb_id: i64) -> Result<Option<MovieInfo>> {
        self.movie_details(tmdb_id, "")
    }

    /// One details call (credits, external ids and releases appended)
    /// supplies everything a movie's sidecar holds but the IMDb rating.
    fn movie_details(&self, tmdb_id: i64, fallback_title: &str) -> Result<Option<MovieInfo>> {
        let title = fallback_title;
        let Some(details) = self.get_opt(
            &format!("/movie/{tmdb_id}"),
            &[("append_to_response", "credits,external_ids,release_dates")],
        )?
        else {
            return Ok(None);
        };
        let imdb_id = details
            .get("imdb_id")
            .or_else(|| details.pointer("/external_ids/imdb_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let collection = details
            .pointer("/belongs_to_collection/name")
            .and_then(Value::as_str)
            .map(str::to_string);

        Ok(Some(MovieInfo {
            tmdb_id,
            title: details
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(title)
                .to_string(),
            year: details
                .get("release_date")
                .and_then(Value::as_str)
                .and_then(|d| d.get(..4))
                .and_then(|y| y.parse().ok()),
            plot: details
                .get("overview")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            genres: names(&details, "genres"),
            billing: movie_billing(&details, &self.country),
            directors: directors(details.get("credits")),
            poster_path: details
                .get("poster_path")
                .and_then(Value::as_str)
                .map(str::to_string),
            imdb_id,
            collection,
        }))
    }

    /// The directors of a film, by its TMDB id; none when TMDB has no such
    /// film (any more).
    pub fn movie_directors(&self, tmdb_id: i64) -> Result<Vec<Person>> {
        Ok(directors(self.get_opt(&format!("/movie/{tmdb_id}/credits"), &[])?.as_ref()))
    }

    /// A series by the id its tvshow.nfo has, so that a sidecar rewritten
    /// for a new field stays about the same series; by name, TMDB's best
    /// match, when it has none that TMDB knows.
    pub fn series(&self, name: &str, tmdb_id: Option<i64>, imdb_id: Option<&str>) -> Result<Option<SeriesInfo>> {
        let known = match (tmdb_id, imdb_id) {
            (Some(id), _) => Some(id),
            (None, Some(imdb_id)) => self
                .get_opt(&format!("/find/{imdb_id}"), &[("external_source", "imdb_id")])?
                .and_then(|found| found.pointer("/tv_results/0/id").and_then(Value::as_i64)),
            (None, None) => None,
        };
        if let Some(id) = known {
            if let Some(info) = self.series_details(id, name)? {
                return Ok(Some(info));
            }
        }
        let json = self.get("/search/tv", &[("query", name), ("include_adult", "false")])?;
        let Some(hit) = json
            .get("results")
            .and_then(|r| r.as_array())
            .and_then(|r| r.first())
        else {
            return Ok(None);
        };
        let tmdb_id = hit.get("id").and_then(Value::as_i64).context("result missing id")?;
        self.series_details(tmdb_id, name)
    }

    /// One details call for everything a tvshow.nfo holds but the rating.
    fn series_details(&self, tmdb_id: i64, fallback_name: &str) -> Result<Option<SeriesInfo>> {
        let Some(details) = self.get_opt(
            &format!("/tv/{tmdb_id}"),
            &[("append_to_response", "external_ids,content_ratings,aggregate_credits")],
        )?
        else {
            return Ok(None);
        };
        Ok(Some(SeriesInfo {
            tmdb_id,
            name: text(&details, "name").unwrap_or_else(|| fallback_name.to_string()),
            poster_path: text(&details, "poster_path"),
            plot: text(&details, "overview"),
            imdb_id: details.get("external_ids").and_then(|ids| text(ids, "imdb_id")),
            first_air_date: iso_date(details.get("first_air_date")),
            genres: names(&details, "genres"),
            billing: series_billing(&details, &self.country),
        }))
    }

    /// One season of a series — its overview and every episode's
    /// (title, overview). One API call covers the whole season.
    pub fn season_details(&self, series_id: i64, season: i64) -> Result<SeasonInfo> {
        // A season TMDB doesn't know just yields no data. A failure must
        // not: it would be written down as "TMDB has nothing", for good.
        let Some(json) = self.get_opt(&format!("/tv/{series_id}/season/{season}"), &[])? else {
            return Ok(SeasonInfo::default());
        };
        let mut out = SeasonInfo {
            overview: json
                .get("overview")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            episodes: HashMap::new(),
        };
        if let Some(episodes) = json.get("episodes").and_then(|e| e.as_array()) {
            for episode in episodes {
                if let (Some(number), Some(name)) = (
                    episode.get("episode_number").and_then(Value::as_i64),
                    episode.get("name").and_then(Value::as_str),
                ) {
                    let overview = episode
                        .get("overview")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    out.episodes.insert(
                        number,
                        EpisodeInfo {
                            title: name.to_string(),
                            overview,
                            aired: iso_date(episode.get("air_date")),
                        },
                    );
                }
            }
        }
        Ok(out)
    }

    /// The IMDb id for one episode.
    pub fn episode_imdb_id(&self, series_id: i64, season: i64, episode: i64) -> Result<Option<String>> {
        // An unknown episode has no id.
        let path = format!("/tv/{series_id}/season/{season}/episode/{episode}/external_ids");
        Ok(self.get_opt(&path, &[])?.and_then(|json| text(&json, "imdb_id")))
    }

    /// Download a poster (w500 rendition, ~500x750) to `dest`.
    pub fn download_poster(&self, poster_path: &str, dest: &std::path::Path) -> Result<()> {
        self.download("w500", poster_path, dest)
    }

    /// Download a photo of somebody (h632 rendition, 421x632) to `dest`.
    pub fn download_portrait(&self, photo_path: &str, dest: &std::path::Path) -> Result<()> {
        self.download("h632", photo_path, dest)
    }

    fn download(&self, size: &str, path: &str, dest: &std::path::Path) -> Result<()> {
        let url = format!("{}/{size}{path}", self.images);
        // These are ~50 KB; read no more than this from the CDN.
        const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
        use std::io::Read;
        let mut bytes = Vec::new();
        self.client
            .get(url)
            .send()
            .context("downloading an image")?
            .error_for_status()?
            .take(MAX_IMAGE_BYTES)
            .read_to_end(&mut bytes)
            .context("reading an image")?;
        media_db::sidecar::write_atomic(dest, &bytes)
            .with_context(|| format!("writing {}", dest.display()))?;
        Ok(())
    }

    fn search(&self, title: &str, year: Option<(&str, i64)>) -> Result<Option<Value>> {
        let year_string;
        let mut params = vec![("query", title), ("include_adult", "false")];
        if let Some((param, y)) = year {
            year_string = y.to_string();
            params.push((param, &year_string));
        }
        let json = self.get("/search/movie", &params)?;
        Ok(json
            .get("results")
            .and_then(|r| r.as_array())
            .and_then(|r| r.first())
            .cloned())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A Tmdb that talks to this machine, where each connection gets the
    /// next of `answers`; joining the thread gives the paths asked for.
    pub(crate) fn stand_in(answers: Vec<(u16, Value)>) -> (Tmdb, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tmdb = Tmdb::new("key".into(), "us");
        tmdb.base = format!("http://{}", listener.local_addr().unwrap());
        tmdb.images = tmdb.base.clone();
        let asked = std::thread::spawn(move || {
            let mut paths = Vec::new();
            for (status, body) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines().map(Result::unwrap);
                let request = lines.next().unwrap();
                paths.push(request.split([' ', '?']).nth(1).unwrap().to_string());
                lines.find(String::is_empty);
                let body = body.to_string();
                write!(stream, "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
            paths
        });
        (tmdb, asked)
    }

    #[test]
    fn a_passing_failure_is_asked_again_and_a_lasting_one_is_not() {
        let (tmdb, asked) = stand_in(vec![(503, json!({})), (429, json!({})), (200, json!({"title": "Heat"}))]);
        assert_eq!(tmdb.movie_by_id(949).unwrap().unwrap().title, "Heat");
        assert_eq!(asked.join().unwrap(), ["/movie/949"; 3]);

        let (tmdb, asked) = stand_in(vec![(500, json!({})), (500, json!({})), (500, json!({}))]);
        assert!(tmdb.movie_by_id(949).is_err());
        assert_eq!(asked.join().unwrap().len(), 3);

        let (tmdb, asked) = stand_in(vec![(401, json!({}))]);
        assert!(tmdb.movie_by_id(949).is_err());
        assert_eq!(asked.join().unwrap().len(), 1, "a bad key stays bad");

        let (tmdb, asked) = stand_in(vec![(404, json!({}))]);
        assert!(tmdb.movie_by_id(949).unwrap().is_none());
        assert_eq!(asked.join().unwrap().len(), 1);
    }

    #[test]
    fn a_failure_is_not_taken_for_an_unknown_season_or_episode() {
        let (tmdb, asked) = stand_in(vec![(404, json!({})), (404, json!({}))]);
        assert!(tmdb.season_details(1, 2).unwrap().episodes.is_empty());
        assert_eq!(tmdb.episode_imdb_id(1, 2, 3).unwrap(), None);
        asked.join().unwrap();

        let (tmdb, asked) = stand_in((0..6).map(|_| (502, json!({}))).collect());
        assert!(tmdb.season_details(1, 2).is_err());
        assert!(tmdb.episode_imdb_id(1, 2, 3).is_err());
        asked.join().unwrap();
    }

    #[test]
    fn a_series_is_found_by_the_id_it_has() {
        let show = || (200, json!({"name": "The Office", "external_ids": {"imdb_id": "tt0290978"}}));
        let found = |id: i64| (200, json!({"tv_results": [{"id": id}]}));
        let hit = || (200, json!({"results": [{"id": 2316}]}));
        for (tmdb_id, imdb_id, answers, paths) in [
            (Some(2996), None, vec![show()], vec!["/tv/2996"]),
            (None, Some("tt0290978"), vec![found(2996), show()], vec!["/find/tt0290978", "/tv/2996"]),
            (None, None, vec![hit(), show()], vec!["/search/tv", "/tv/2316"]),
            // An id TMDB doesn't know: by name after all.
            (None, Some("tt0"), vec![(200, json!({"tv_results": []})), hit(), show()], vec!["/find/tt0", "/search/tv", "/tv/2316"]),
            (Some(1), None, vec![(404, json!({})), hit(), show()], vec!["/tv/1", "/search/tv", "/tv/2316"]),
        ] {
            let (tmdb, asked) = stand_in(answers);
            let info = tmdb.series("the office", tmdb_id, imdb_id).unwrap().unwrap();
            assert_eq!((info.name.as_str(), info.imdb_id.as_deref()), ("The Office", Some("tt0290978")));
            assert_eq!(asked.join().unwrap(), paths);
        }
    }

    /// Shapes as in TMDB's published API description.
    #[test]
    fn a_films_billing() {
        let release = |certification: &str, kind: i64| json!({"certification": certification, "type": kind});
        let details = json!({
            "tagline": "Mischief. Mayhem. Soap.",
            "production_companies": [{"name": "A"}, {"name": "B"}, {"name": "C"}, {"name": "D"}],
            "credits": {"cast": [
                {"name": "Edward Norton", "character": "The Narrator", "order": 0},
                {"name": "Somebody", "character": "", "order": 1},
                {"name": "", "character": "Nobody", "order": 2}]},
            "release_dates": {"results": [
                {"iso_3166_1": "GB", "release_dates": [release("18", 3)]},
                {"iso_3166_1": "US", "release_dates": [release("", 1), release("NR", 5), release("R", 3)]},
                {"iso_3166_1": "FR", "release_dates": [release("", 3)]}]},
        });
        let billing = movie_billing(&details, "US");
        assert_eq!(billing.tagline.as_deref(), Some("Mischief. Mayhem. Soap."));
        assert_eq!(billing.certificate.as_deref(), Some("R"), "the cinema's, not the disc's");
        assert_eq!(billing.studios, ["A", "B", "C"]);
        assert_eq!(billing.cast, [
            CastMember { name: "Edward Norton".into(), role: Some("The Narrator".into()) },
            CastMember { name: "Somebody".into(), role: None },
        ]);
        assert_eq!(movie_billing(&details, "GB").certificate.as_deref(), Some("18"));
        for unknown in ["FR", "CA"] {
            assert_eq!(movie_billing(&details, unknown).certificate, None);
        }
        assert_eq!(movie_billing(&json!({"tagline": ""}), "US"), Billing::default());
    }

    #[test]
    fn a_series_billing() {
        let regular = |n: usize| json!({"name": format!("P{n}"), "roles": [{"character": format!("R{n}")}, {"character": "x"}]});
        let details = json!({
            "tagline": "Winter Is Coming",
            "networks": [{"name": "HBO"}],
            "content_ratings": {"results": [{"iso_3166_1": "DE", "rating": "16"}, {"iso_3166_1": "US", "rating": "TV-MA"}]},
            "aggregate_credits": {"cast": (0..40).map(regular).collect::<Vec<_>>()},
        });
        let billing = series_billing(&details, "US");
        assert_eq!(billing.certificate.as_deref(), Some("TV-MA"));
        assert_eq!(billing.studios, ["HBO"]);
        assert_eq!(billing.cast.len(), Billing::MAX_CAST);
        assert_eq!(billing.cast[1], CastMember { name: "P1".into(), role: Some("R1".into()) });
    }
}
