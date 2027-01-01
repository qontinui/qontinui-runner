//! Which errors this build contains a fix for: the files of
//! `src-tauri/runner-error-fixes`, compiled in by the build script.

/// The fix for one report.
#[derive(Debug, PartialEq, Eq)]
pub struct Mark {
    /// `<signature>-<first 8 characters of the report's id>`
    pub name: &'static str,
    /// The source file the fix changes.
    pub file: &'static str,
}

/// Every fix in this build.
pub static MARKS: &[Mark] = include!(concat!(env!("OUT_DIR"), "/runner_error_fixes.rs"));

/// Is this fix in `marks`?
pub fn contains(marks: &[Mark], name: &str) -> bool {
    marks.iter().any(|mark| mark.name == name)
}

/// The signatures of the fixes that change `file`.
pub fn for_file<'a>(marks: &'a [Mark], file: &'a str) -> impl Iterator<Item = &'static str> + 'a {
    marks
        .iter()
        .filter(move |mark| mark.file == file)
        .filter_map(|mark| Some(mark.name.split_once('-')?.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: &[Mark] = &[
        Mark {
            name: "8cde81e045eae6b2-498fa38c",
            file: "src-tauri/src/a.rs",
        },
        Mark {
            name: "d0eed7943de34f32-8a2ac33b",
            file: "src-tauri/src/b.rs",
        },
    ];

    /// Without the folder the build script writes an empty table and says nothing.
    #[test]
    fn the_folder_of_the_fixes_is_there() {
        let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/runner-error-fixes");
        assert!(std::path::Path::new(folder).join("README").is_file());
    }

    #[test]
    fn a_fix_is_found_by_its_whole_name() {
        assert!(contains(TWO, "d0eed7943de34f32-8a2ac33b"));
        assert!(!contains(TWO, "d0eed7943de34f32-498fa38c"));
        assert!(!contains(TWO, "d0eed7943de34f32"));
    }

    #[test]
    fn a_file_names_the_errors_fixed_in_it() {
        let found: Vec<_> = for_file(TWO, "src-tauri/src/b.rs").collect();
        assert_eq!(found, ["d0eed7943de34f32"]);
        assert_eq!(for_file(TWO, "src-tauri/src/c.rs").count(), 0);
    }
}
