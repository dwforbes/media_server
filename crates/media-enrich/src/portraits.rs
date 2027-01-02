//! Photos of the directors, for the server to put on their folders. They
//! are kept by name in `portraits`, beside the catalog: a director is no
//! file in the library to have a sidecar. Beside them an empty `NAME.none`
//! says TMDB had no photo, which is asked again after a while.
//!
//! Whose photo it is comes from the credits of a film of theirs, never
//! from a search for the name, which others may share. Films looked up in
//! the same run have told already; for the rest it takes one call for each
//! film that has a director still without one.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use media_db::paths;

use crate::tmdb::{Person, Tmdb};

/// How long to take TMDB's word that there is no photo of somebody.
const ASK_AGAIN: Duration = Duration::from_secs(90 * 24 * 3600);

pub struct Portraits {
    dir: PathBuf,
    /// Fetch them all again.
    refresh: bool,
    /// Films with a TMDB id, and the directors their sidecars name.
    films: Vec<(i64, Vec<String>)>,
    /// What TMDB said of somebody in this run: where their photo is.
    told: HashMap<String, Option<String>>,
}

impl Portraits {
    pub fn new(state_dir: &Path, refresh: bool) -> Self {
        Self { dir: state_dir.join(paths::PORTRAITS), refresh, films: Vec::new(), told: HashMap::new() }
    }

    /// A film in the library, as its sidecar has it.
    pub fn film(&mut self, tmdb_id: i64, directors: Vec<String>) {
        if !directors.is_empty() {
            self.films.push((tmdb_id, directors));
        }
    }

    /// Directors as TMDB has just given them.
    pub fn learn(&mut self, directors: &[Person]) {
        for person in directors {
            let photo = self.told.entry(person.name.clone()).or_default();
            *photo = photo.take().or_else(|| person.photo.clone());
        }
    }

    fn files(&self, name: &str) -> Option<(PathBuf, PathBuf)> {
        let file = paths::file_name_for(name)?;
        Some((self.dir.join(format!("{file}.jpg")), self.dir.join(format!("{file}.none"))))
    }

    /// The directors with nothing on file.
    pub fn missing(&self) -> BTreeSet<String> {
        let names = self.films.iter().flat_map(|(_, names)| names).chain(self.told.keys());
        names
            .filter(|name| {
                // One that can't be a file name can't be kept either.
                let Some((photo, none)) = self.files(name) else { return false };
                let asked = || std::fs::metadata(none).and_then(|m| m.modified());
                let lately = || asked().is_ok_and(|t| t.elapsed().is_ok_and(|age| age < ASK_AGAIN));
                self.refresh || !(photo.exists() || lately())
            })
            .cloned()
            .collect()
    }

    /// Get what is missing; how many photos that came to. A failure to
    /// look people up ends the lookups, not the run, and is returned when
    /// the photos known of by then are fetched.
    pub fn fetch(&mut self, tmdb: &Tmdb, delay: Duration) -> (usize, Result<()>) {
        let missing = self.missing();
        if missing.is_empty() {
            return (0, Ok(()));
        }
        if let Err(err) = std::fs::create_dir_all(&self.dir) {
            return (0, Err(err).with_context(|| format!("creating {}", self.dir.display())));
        }
        let mut outcome = Ok(());
        for (film, names) in std::mem::take(&mut self.films) {
            if !names.iter().any(|n| missing.contains(n) && !self.told.contains_key(n)) {
                continue;
            }
            match tmdb.movie_directors(film) {
                Ok(directors) => self.learn(&directors),
                Err(err) => {
                    outcome = Err(err.context("looking up directors"));
                    break;
                }
            }
            std::thread::sleep(delay);
        }
        let mut fetched = 0;
        for name in &missing {
            let Some((photo, none)) = self.files(name) else { continue };
            let done = match self.told.get(name) {
                Some(Some(remote)) => tmdb.download_portrait(remote, &photo).map(|()| {
                    fetched += 1;
                    let _ = std::fs::remove_file(&none);
                }),
                // No photo, or nobody by this name in the films' credits. A
                // photo from before is as good as ever.
                Some(None) => std::fs::write(&none, "").map_err(Into::into),
                None if outcome.is_ok() => std::fs::write(&none, "").map_err(Into::into),
                // Not asked about, after all.
                None => Ok(()),
            };
            if let Err(err) = done {
                eprintln!("portrait of {name} not written: {err:#}");
            }
        }
        println!("portraits: {fetched} fetched of {} missing", missing.len());
        (fetched, outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmdb::tests::stand_in;
    use serde_json::{json, Value};

    fn credits(directors: &[(&str, Option<&str>)]) -> (u16, Value) {
        let crew = directors.iter().map(|(name, photo)| json!({"name": name, "job": "Director", "profile_path": photo}));
        (200, json!({"crew": crew.chain([json!({"name": "Hans Zimmer", "job": "Composer", "profile_path": "/z.jpg"})]).collect::<Vec<_>>()}))
    }

    fn names(of: &[&str]) -> Vec<String> {
        of.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn each_is_asked_about_once_and_a_failure_proves_nothing() {
        let dir = std::env::temp_dir().join(format!("portraits-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let library = |refresh: bool| {
            let mut p = Portraits::new(&dir, refresh);
            p.film(1, names(&["Ang Lee"]));
            p.film(2, names(&["Joel Coen", "Ethan Coen"]));
            p.film(3, names(&["Joel Coen"]));
            p.film(4, names(&["Somebody Else"]));
            p.film(5, vec![]);
            p
        };
        let on_file = || {
            let mut list: Vec<String> = std::fs::read_dir(dir.join("portraits"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            list.sort();
            list
        };
        let photo = || (200, json!("the picture"));

        // TMDB fails at film 2: nobody in it is put down as having none.
        let mut p = library(false);
        let down = || (500, json!({}));
        let (tmdb, asked) = stand_in(vec![credits(&[("Ang Lee", Some("/lee.jpg"))]), down(), down(), down(), photo()]);
        let (fetched, outcome) = p.fetch(&tmdb, Duration::ZERO);
        assert!(fetched == 1 && outcome.is_err());
        assert_eq!(asked.join().unwrap().last().unwrap(), "/h632/lee.jpg");
        assert_eq!(on_file(), ["Ang Lee.jpg"]);

        // The rest: Joel's other film isn't asked about, and a name the
        // credits don't have is settled as well. Just enriched: no call.
        let mut p = library(false);
        p.learn(&[Person { name: "New/Comer".into(), photo: Some("/new.jpg".into()) }]);
        let (tmdb, asked) = stand_in(vec![
            credits(&[("Joel Coen", Some("/joel.jpg")), ("Ethan Coen", None)]),
            credits(&[("Someone Else", Some("/else.jpg"))]),
            photo(),
            photo(),
        ]);
        let (fetched, outcome) = p.fetch(&tmdb, Duration::ZERO);
        assert!(fetched == 2 && outcome.is_ok());
        assert_eq!(asked.join().unwrap(), ["/movie/2/credits", "/movie/4/credits", "/h632/joel.jpg", "/h632/new.jpg"]);
        assert_eq!(on_file(), ["Ang Lee.jpg", "Ethan Coen.none", "Joel Coen.jpg", "New-Comer.jpg", "Somebody Else.none"]);

        // Nothing to do, until asked to do it all again.
        assert!(library(false).missing().is_empty());
        assert_eq!(library(true).missing().len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
