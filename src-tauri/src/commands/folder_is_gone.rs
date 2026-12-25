//! Whether a folder is gone, for the window before it opens a terminal in it.
//!
//! Not the file plugin: on Linux and macOS its scope leaves out every path with a
//! dot folder in it (`<repo>/.claude/worktrees/x`), and it answers with an error.

use std::io::{ErrorKind, Result};

/// True only when that is certain. A path that cannot be looked at may be there.
#[tauri::command]
pub async fn folder_is_gone(path: String) -> bool {
    is_gone(tokio::fs::metadata(path).await.map(|found| found.is_dir()))
}

/// `is_dir`: whether what stands at the path is a folder.
fn is_gone(is_dir: Result<bool>) -> bool {
    match is_dir {
        Ok(is_dir) => !is_dir,
        Err(e) => e.kind() == ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_folder_below_a_dot_folder_is_seen() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(".claude").join("worktrees").join("x");
        let path = || folder.to_string_lossy().into_owned();
        assert!(folder_is_gone(path()).await);
        std::fs::create_dir_all(&folder).unwrap();
        assert!(!folder_is_gone(path()).await);
    }

    #[test]
    fn what_cannot_be_looked_at_is_not_gone() {
        assert!(!is_gone(Err(ErrorKind::PermissionDenied.into())));
        assert!(is_gone(Err(ErrorKind::NotFound.into())));
        assert!(is_gone(Ok(false)));
    }
}
