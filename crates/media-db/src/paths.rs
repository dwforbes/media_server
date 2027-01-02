//! How the names of files are written in the catalog, whatever the
//! system: '/' between folders, relative to a root, and none of the
//! folders the system keeps for itself.

use std::path::{Path, MAIN_SEPARATOR};

/// A path under a root as the catalog stores it. Windows separates
/// folders with '\', which everywhere else is a legal character in a name.
pub fn catalog_rel(rel: &Path) -> String {
    slashed(&rel.to_string_lossy(), MAIN_SEPARATOR)
}

fn slashed(rel: &str, separator: char) -> String {
    rel.replace(separator, "/")
}

/// A root as the catalog stores it: no separator at the end, except that
/// a whole Windows drive keeps its own ("D:" alone means the current
/// folder on that drive).
pub fn catalog_root(root: &Path) -> String {
    trimmed(&root.to_string_lossy(), MAIN_SEPARATOR)
}

fn trimmed(root: &str, separator: char) -> String {
    let trimmed = root.trim_end_matches(['/', separator]);
    if separator == '\\' && trimmed.ends_with(':') {
        return format!("{trimmed}\\");
    }
    trimmed.to_string()
}

/// Where photos of people are kept, beside the catalog, named with
/// `file_name_for`: media-enrich puts them there and the server shows them.
pub const PORTRAITS: &str = "portraits";

/// A name as a file can have it on any system, without an extension: a '-'
/// for each character some of them don't allow. None if it can't be one.
pub fn file_name_for(name: &str) -> Option<String> {
    let name: String = name
        .trim()
        .chars()
        .map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { '-' } else { c })
        .collect();
    (!name.is_empty() && name.len() <= 200).then_some(name)
}

/// A file or folder no walk should enter or list: hidden ones, and those
/// at the top of a Windows drive, one of which holds deleted videos.
pub fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
        || name.eq_ignore_ascii_case("$RECYCLE.BIN")
        || name.eq_ignore_ascii_case("System Volume Information")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_name_can_be_a_file_name_or_is_none() {
        assert_eq!(file_name_for(" Arthur Rankin Jr. ").as_deref(), Some("Arthur Rankin Jr."));
        assert_eq!(file_name_for("../a\\b:c\n?").as_deref(), Some("..-a-b-c--"));
        assert_eq!(file_name_for("是枝裕和").as_deref(), Some("是枝裕和"));
        assert_eq!(file_name_for("  "), None);
        assert_eq!(file_name_for(&"é".repeat(101)), None);
    }

    #[test]
    fn both_systems_give_the_same_names() {
        assert_eq!(slashed(r"Show\Season 1\a.mp4", '\\'), "Show/Season 1/a.mp4");
        // Not a separator here, so not one in the catalog.
        assert_eq!(slashed(r"AC\DC/a.mp3", '/'), r"AC\DC/a.mp3");
        assert_eq!(catalog_rel(&Path::new("Show").join("a.mp4")), "Show/a.mp4");

        assert_eq!(trimmed(r"D:\Movies\", '\\'), r"D:\Movies");
        assert_eq!(trimmed("D:/Movies/", '\\'), "D:/Movies");
        assert_eq!(trimmed(r"D:\", '\\'), r"D:\");
        assert_eq!(trimmed("D:/", '\\'), r"D:\");
        assert_eq!(trimmed("/mnt/media/", '/'), "/mnt/media");
    }

    #[test]
    fn the_recycle_bin_is_not_a_library() {
        for name in [".Trashes", "$RECYCLE.BIN", "$Recycle.Bin", "System Volume Information"] {
            assert!(is_hidden(name), "{name}");
        }
        assert!(!is_hidden("$9.99 (2008).mp4"));
    }
}
