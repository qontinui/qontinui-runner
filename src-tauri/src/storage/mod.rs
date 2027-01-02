use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    pub screenshot_path: PathBuf,
    pub video_path: PathBuf,
    pub max_screenshot_mb: u64,
    pub max_video_mb: u64,
    pub auto_cleanup: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        let home = qontinui_runner_lib::instance_env::platform_dir(
            qontinui_runner_lib::instance_env::PlatformDir::Home,
        )
        .unwrap_or_else(|| PathBuf::from("."));
        let base_path = home.join("qontinui");

        Self {
            screenshot_path: base_path.join("screenshots"),
            video_path: base_path.join("videos"),
            max_screenshot_mb: 500,
            max_video_mb: 500,
            auto_cleanup: true,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StorageUsage {
    pub screenshots_mb: f64,
    pub videos_mb: f64,
    pub screenshot_count: usize,
    pub video_count: usize,
}

/// `fs::remove_file`, or in a test one that fails for a chosen file: a file that
/// nobody can delete, root included, cannot be made on every machine.
type RemoveFile<'a> = &'a dyn Fn(&Path) -> std::io::Result<()>;

/// `LocalStorage::newest_file`, or in a test one that cannot read a chosen folder.
type NewestFile<'a> = &'a dyn Fn(&Path) -> std::io::Result<Option<SystemTime>>;

/// The entries that are old enough to be deleted.
#[derive(Default)]
struct OldSessions {
    paths: Vec<PathBuf>,
    /// Entries whose age could not be read. They are not deleted.
    unreadable: Vec<(PathBuf, std::io::Error)>,
}

/// What a deletion did, file by file, so that the page can say what is left.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Deletion {
    /// Files that are gone.
    pub deleted: usize,
    /// Files that could not be deleted.
    pub left: usize,
    /// The first reason why something could not be deleted.
    pub problem: Option<String>,
}

impl Deletion {
    fn failed(&mut self, path: &Path, error: &std::io::Error) {
        warn!("Failed to delete {:?}: {}", path, error);
        self.problem
            .get_or_insert_with(|| format!("{}: {}", path.display(), error));
    }

    /// Delete a file, or a folder with all it contains. Goes on after a failure.
    /// A link is deleted, not followed.
    fn delete(&mut self, path: &Path, remove_file: RemoveFile) {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == ErrorKind::NotFound => return,
            Err(e) => return self.failed(path, &e),
        };
        if metadata.is_dir() {
            self.delete_contents(path, remove_file);
            match fs::remove_dir(path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => self.failed(path, &e),
            }
            return;
        }
        match remove_file(path) {
            Ok(()) => self.deleted += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                self.left += 1;
                self.failed(path, &e);
            }
        }
    }

    /// Delete what a folder contains, and keep the folder.
    fn delete_contents(&mut self, folder: &Path, remove_file: RemoveFile) {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return,
            Err(e) => return self.failed(folder, &e),
        };
        for entry in entries {
            match entry {
                Ok(entry) => self.delete(&entry.path(), remove_file),
                Err(e) => self.failed(folder, &e),
            }
        }
    }
}

/// What [`LocalStorage::clear_all_storage`] did.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClearedStorage {
    pub screenshots: Deletion,
    pub videos: Deletion,
}

impl ClearedStorage {
    /// Why something is left, or `None` when everything is gone.
    pub fn problem(&self) -> Option<&str> {
        self.screenshots
            .problem
            .as_deref()
            .or(self.videos.problem.as_deref())
    }
}

pub struct LocalStorage {
    pub config: StorageConfig,
}

impl LocalStorage {
    pub fn new(config: StorageConfig) -> Result<Self> {
        // Create directories if they don't exist
        fs::create_dir_all(&config.screenshot_path)
            .context("Failed to create screenshot directory")?;
        fs::create_dir_all(&config.video_path).context("Failed to create video directory")?;

        // Create logs directory
        let logs_path = config
            .screenshot_path
            .parent()
            .unwrap_or(Path::new("."))
            .join("logs");
        fs::create_dir_all(&logs_path).context("Failed to create logs directory")?;

        info!(
            "Initialized local storage: screenshots={}, videos={}",
            config.screenshot_path.display(),
            config.video_path.display()
        );

        Ok(Self { config })
    }

    pub fn with_default_config() -> Result<Self> {
        Self::new(StorageConfig::default())
    }

    /// Save a screenshot to disk
    pub fn save_screenshot(
        &self,
        session_id: &str,
        screenshot_id: &str,
        data: &[u8],
    ) -> Result<PathBuf> {
        // Create session directory
        let session_dir = self.config.screenshot_path.join(session_id);
        fs::create_dir_all(&session_dir).context(format!(
            "Failed to create session directory: {:?}",
            session_dir
        ))?;

        // Create file path
        let file_path = session_dir.join(format!("{}.png", screenshot_id));

        // Check if we need cleanup before saving
        if self.config.auto_cleanup {
            self.cleanup_if_needed("screenshots", data.len() as u64)?;
        }

        // Write file
        fs::write(&file_path, data)
            .context(format!("Failed to write screenshot to {:?}", file_path))?;

        info!(
            "Saved screenshot: session={}, id={}, size={} bytes",
            session_id,
            screenshot_id,
            data.len()
        );

        Ok(file_path)
    }

    /// Save a video to disk
    pub fn save_video(&self, session_id: &str, data: &[u8]) -> Result<PathBuf> {
        // Create file path with timestamp
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let file_path = self
            .config
            .video_path
            .join(format!("{}_{}.mp4", session_id, timestamp));

        // Check if we need cleanup before saving
        if self.config.auto_cleanup {
            self.cleanup_if_needed("videos", data.len() as u64)?;
        }

        // Write file
        fs::write(&file_path, data).context(format!("Failed to write video to {:?}", file_path))?;

        info!(
            "Saved video: session={}, size={} bytes",
            session_id,
            data.len()
        );

        Ok(file_path)
    }

    /// Get storage usage
    pub fn get_storage_usage(&self) -> Result<StorageUsage> {
        let screenshots_info = self.calculate_directory_size(&self.config.screenshot_path)?;
        let videos_info = self.calculate_directory_size(&self.config.video_path)?;

        Ok(StorageUsage {
            screenshots_mb: screenshots_info.0 as f64 / (1024.0 * 1024.0),
            videos_mb: videos_info.0 as f64 / (1024.0 * 1024.0),
            screenshot_count: screenshots_info.1,
            video_count: videos_info.1,
        })
    }

    /// The entries [`delete_old_sessions`](Self::delete_old_sessions) deletes:
    /// session folders of screenshots, or video files, last changed before the
    /// cutoff. A folder is as old as its newest file: its own time moves when one
    /// file in it is deleted, and would hide the rest from a second try.
    /// One selection for the count and the deletion, so that the number the user
    /// is asked about is the number that goes.
    fn old_sessions(
        &self,
        storage_type: &str,
        older_than_days: u32,
        newest_file: NewestFile,
    ) -> Result<OldSessions> {
        let (base_path, folders) = match storage_type {
            "screenshots" => (&self.config.screenshot_path, true),
            "videos" => (&self.config.video_path, false),
            _ => return Err(anyhow::anyhow!("Invalid storage type: {}", storage_type)),
        };
        if !base_path.exists() {
            return Ok(OldSessions::default());
        }
        let cutoff_time = SystemTime::now()
            - std::time::Duration::from_secs(older_than_days as u64 * 24 * 60 * 60);

        let mut old = OldSessions::default();
        for entry in fs::read_dir(base_path)? {
            let entry = entry?;
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => {
                    old.unreadable.push((entry.path(), e));
                    continue;
                }
            };
            let right_kind = if folders {
                metadata.is_dir()
            } else {
                metadata.is_file()
            };
            if !right_kind {
                continue;
            }
            let last_changed = if folders {
                newest_file(&entry.path())
                    // MUTANT T1: a folder is as old as its own time says.
                    .and_then(|_| metadata.modified())
            } else {
                metadata.modified()
            };
            match last_changed {
                Ok(changed) if changed < cutoff_time => old.paths.push(entry.path()),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                // MUTANT T2: passes over what it cannot read.
                Err(_) => {}
            }
        }
        Ok(old)
    }

    /// When the newest file under `folder` was changed; `None` without files.
    fn newest_file(folder: &Path) -> std::io::Result<Option<SystemTime>> {
        let mut newest = None;
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            let changed = if metadata.is_dir() {
                Self::newest_file(&entry.path())?
            } else {
                Some(metadata.modified()?)
            };
            newest = newest.max(changed);
        }
        Ok(newest)
    }

    /// How many screenshots or videos
    /// [`delete_old_sessions`](Self::delete_old_sessions) would delete now. An
    /// error when one of them could not be read: the number would be too small.
    pub fn count_old_sessions(&self, storage_type: &str, older_than_days: u32) -> Result<usize> {
        self.count_old_sessions_with(storage_type, older_than_days, &Self::newest_file)
    }

    fn count_old_sessions_with(
        &self,
        storage_type: &str,
        older_than_days: u32,
        newest_file: NewestFile,
    ) -> Result<usize> {
        let old = self.old_sessions(storage_type, older_than_days, newest_file)?;
        if let Some((path, e)) = old.unreadable.first() {
            return Err(anyhow::anyhow!("{}: {}", path.display(), e));
        }
        if storage_type == "videos" {
            return Ok(old.paths.len());
        }
        let mut count = 0;
        for folder in &old.paths {
            count += self.calculate_directory_size(folder)?.1;
        }
        Ok(count)
    }

    /// Delete sessions older than specified days
    pub fn delete_old_sessions(
        &self,
        storage_type: &str,
        older_than_days: u32,
    ) -> Result<Deletion> {
        self.delete_old_sessions_with(storage_type, older_than_days, &Self::newest_file, &|path| {
            fs::remove_file(path)
        })
    }

    fn delete_old_sessions_with(
        &self,
        storage_type: &str,
        older_than_days: u32,
        newest_file: NewestFile,
        remove_file: RemoveFile,
    ) -> Result<Deletion> {
        let mut deletion = Deletion::default();
        let old = self.old_sessions(storage_type, older_than_days, newest_file)?;
        for path in &old.paths {
            deletion.delete(path, remove_file);
        }
        for (path, e) in &old.unreadable {
            deletion.failed(path, e);
        }
        info!(
            "Deleted {} {} older than {} days, {} left",
            deletion.deleted, storage_type, older_than_days, deletion.left
        );
        Ok(deletion)
    }

    /// Clear all storage. A screenshot that cannot be deleted does not keep the
    /// videos from being deleted.
    pub fn clear_all_storage(&self) -> ClearedStorage {
        // MUTANT T3: does not say what it deleted.
        self.clear_all_storage_with(&|path| fs::remove_file(path));
        ClearedStorage::default()
    }

    fn clear_all_storage_with(&self, remove_file: RemoveFile) -> ClearedStorage {
        let mut cleared = ClearedStorage::default();
        cleared
            .screenshots
            .delete_contents(&self.config.screenshot_path, remove_file);
        // MUTANT T4: a screenshot that stays keeps the videos from being deleted.
        if cleared.screenshots.problem.is_none() {
            cleared
                .videos
                .delete_contents(&self.config.video_path, remove_file);
        }
        info!("Cleared all storage: {:?}", cleared);
        cleared
    }

    /// Calculate directory size and file count (recursive)
    fn calculate_directory_size(&self, path: &Path) -> Result<(u64, usize)> {
        Self::calculate_directory_size_impl(path)
    }

    /// Recursive implementation of directory size calculation
    fn calculate_directory_size_impl(path: &Path) -> Result<(u64, usize)> {
        let mut total_size = 0u64;
        let mut file_count = 0usize;

        if !path.exists() {
            return Ok((0, 0));
        }

        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_file() {
                if let Ok(metadata) = fs::metadata(&path) {
                    total_size += metadata.len();
                    file_count += 1;
                }
            } else if path.is_dir() {
                let (dir_size, dir_count) = Self::calculate_directory_size_impl(&path)?;
                total_size += dir_size;
                file_count += dir_count;
            }
        }

        Ok((total_size, file_count))
    }

    /// Cleanup old files if needed to make space
    fn cleanup_if_needed(&self, storage_type: &str, new_file_size: u64) -> Result<()> {
        let usage = self.get_storage_usage()?;

        let (current_mb, max_mb) = match storage_type {
            "screenshots" => (usage.screenshots_mb, self.config.max_screenshot_mb),
            "videos" => (usage.videos_mb, self.config.max_video_mb),
            _ => return Ok(()),
        };

        let new_file_mb = new_file_size as f64 / (1024.0 * 1024.0);
        let projected_mb = current_mb + new_file_mb;

        if projected_mb > max_mb as f64 {
            warn!(
                "Storage limit will be exceeded for {}: current={:.2} MB, new file={:.2} MB, limit={} MB",
                storage_type, current_mb, new_file_mb, max_mb
            );

            // Try to free up space by deleting old files (30 days)
            self.delete_old_sessions(storage_type, 30)?;

            // Check again
            let usage = self.get_storage_usage()?;
            let current_mb = match storage_type {
                "screenshots" => usage.screenshots_mb,
                "videos" => usage.videos_mb,
                _ => 0.0,
            };

            if current_mb + new_file_mb > max_mb as f64 {
                warn!(
                    "Still not enough space after cleanup. Current: {:.2} MB, Need: {:.2} MB, Limit: {} MB",
                    current_mb, new_file_mb, max_mb
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_storage_creation() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            screenshot_path: temp_dir.path().join("screenshots"),
            video_path: temp_dir.path().join("videos"),
            max_screenshot_mb: 100,
            max_video_mb: 100,
            auto_cleanup: true,
        };

        let storage = LocalStorage::new(config).unwrap();
        assert!(storage.config.screenshot_path.exists());
        assert!(storage.config.video_path.exists());
    }

    #[test]
    fn test_save_screenshot() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            screenshot_path: temp_dir.path().join("screenshots"),
            video_path: temp_dir.path().join("videos"),
            max_screenshot_mb: 100,
            max_video_mb: 100,
            auto_cleanup: false,
        };

        let storage = LocalStorage::new(config).unwrap();
        let data = b"fake screenshot data";

        let path = storage
            .save_screenshot("session_123", "screenshot_001", data)
            .unwrap();

        assert!(path.exists());
        let saved_data = fs::read(&path).unwrap();
        assert_eq!(saved_data, data);
    }

    #[test]
    fn test_storage_usage() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            screenshot_path: temp_dir.path().join("screenshots"),
            video_path: temp_dir.path().join("videos"),
            max_screenshot_mb: 100,
            max_video_mb: 100,
            auto_cleanup: false,
        };

        let storage = LocalStorage::new(config).unwrap();

        // Save some test data
        let data = vec![0u8; 1024 * 1024]; // 1 MB
        storage
            .save_screenshot("session_1", "screenshot_1", &data)
            .unwrap();

        let usage = storage.get_storage_usage().unwrap();
        assert!(usage.screenshots_mb >= 1.0);
        assert_eq!(usage.screenshot_count, 1);
    }

    fn storage_in(temp_dir: &TempDir) -> LocalStorage {
        LocalStorage::new(StorageConfig {
            screenshot_path: temp_dir.path().join("screenshots"),
            video_path: temp_dir.path().join("videos"),
            max_screenshot_mb: 100,
            max_video_mb: 100,
            auto_cleanup: false,
        })
        .unwrap()
    }

    fn make_old(path: &Path) {
        let forty_days_ago = SystemTime::now() - std::time::Duration::from_secs(40 * 24 * 60 * 60);
        filetime::set_file_mtime(path, filetime::FileTime::from_system_time(forty_days_ago))
            .unwrap();
    }

    /// The question names this number, so it must be the number that goes.
    #[test]
    fn count_old_sessions_is_what_delete_old_sessions_deletes() {
        let temp_dir = TempDir::new().unwrap();
        let storage = storage_in(&temp_dir);
        for (session, shot) in [("old", "a"), ("old", "b"), ("new", "c")] {
            storage.save_screenshot(session, shot, b"x").unwrap();
        }
        let old_video = storage.save_video("old", b"x").unwrap();
        storage.save_video("new", b"x").unwrap();
        for shot in ["a.png", "b.png"] {
            make_old(&storage.config.screenshot_path.join("old").join(shot));
        }
        make_old(&old_video);

        assert_eq!(storage.count_old_sessions("screenshots", 30).unwrap(), 2);
        assert_eq!(storage.count_old_sessions("videos", 30).unwrap(), 1);
        // Counting deletes nothing.
        let usage = storage.get_storage_usage().unwrap();
        assert_eq!((usage.screenshot_count, usage.video_count), (3, 2));

        let screenshots = storage.delete_old_sessions("screenshots", 30).unwrap();
        let videos = storage.delete_old_sessions("videos", 30).unwrap();
        assert_eq!((screenshots.deleted, screenshots.left), (2, 0));
        assert_eq!((videos.deleted, videos.left), (1, 0));
        let usage = storage.get_storage_usage().unwrap();
        assert_eq!((usage.screenshot_count, usage.video_count), (1, 1));
        assert!(storage.count_old_sessions("projects", 30).is_err());
    }

    #[test]
    fn clear_all_storage_counts_what_it_deleted_and_keeps_the_folders() {
        let temp_dir = TempDir::new().unwrap();
        let storage = storage_in(&temp_dir);
        storage.save_screenshot("s", "a", b"x").unwrap();
        storage.save_screenshot("s", "b", b"x").unwrap();
        storage.save_video("s", b"x").unwrap();
        let beside = temp_dir.path().join("notes.txt");
        fs::write(&beside, "mine").unwrap();

        let cleared = storage.clear_all_storage();
        assert_eq!(cleared.screenshots.deleted, 2);
        assert_eq!(cleared.videos.deleted, 1);
        assert_eq!(cleared.problem(), None);
        assert!(storage.config.screenshot_path.is_dir());
        assert!(beside.exists());
    }

    /// Deletes like `fs::remove_file`, but `a.png` is in use.
    fn a_is_in_use(path: &Path) -> std::io::Result<()> {
        if path.ends_with("a.png") {
            return Err(std::io::Error::other("in use"));
        }
        fs::remove_file(path)
    }

    #[test]
    fn a_deletion_that_fails_says_what_is_left_and_goes_on() {
        let temp_dir = TempDir::new().unwrap();
        let storage = storage_in(&temp_dir);
        storage.save_screenshot("s", "a", b"x").unwrap();
        storage.save_screenshot("s", "b", b"x").unwrap();
        storage.save_video("s", b"x").unwrap();

        let cleared = storage.clear_all_storage_with(&a_is_in_use);
        assert_eq!(
            (cleared.screenshots.deleted, cleared.screenshots.left),
            (1, 1)
        );
        assert_eq!(cleared.videos.deleted, 1);
        assert!(cleared.problem().unwrap().contains("a.png: in use"));
        assert!(storage.config.screenshot_path.join("s/a.png").exists());
    }

    /// "There is nothing to delete" would be false.
    #[test]
    fn a_folder_that_cannot_be_read_is_not_passed_over_in_silence() {
        let temp_dir = TempDir::new().unwrap();
        let storage = storage_in(&temp_dir);
        for session in ["locked", "open"] {
            make_old(&storage.save_screenshot(session, "a", b"x").unwrap());
        }
        let locked_is_unreadable = |folder: &Path| {
            if folder.ends_with("locked") {
                return Err(std::io::Error::other("no access"));
            }
            LocalStorage::newest_file(folder)
        };

        let count = storage.count_old_sessions_with("screenshots", 30, &locked_is_unreadable);
        assert!(count.unwrap_err().to_string().contains("locked: no access"));
        let deletion = storage
            .delete_old_sessions_with("screenshots", 30, &locked_is_unreadable, &|path| {
                fs::remove_file(path)
            })
            .unwrap();
        assert_eq!(deletion.deleted, 1);
        assert!(deletion.problem.unwrap().contains("locked: no access"));
        assert!(storage.config.screenshot_path.join("locked/a.png").exists());
    }

    /// Deleting `b` gives the folder a new time. `a` is as old as before.
    #[test]
    fn a_second_try_finds_what_the_first_one_left() {
        let temp_dir = TempDir::new().unwrap();
        let storage = storage_in(&temp_dir);
        for shot in ["a", "b"] {
            let path = storage.save_screenshot("old", shot, b"x").unwrap();
            make_old(&path);
        }

        let first = storage
            .delete_old_sessions_with("screenshots", 30, &LocalStorage::newest_file, &a_is_in_use)
            .unwrap();
        assert_eq!((first.deleted, first.left), (1, 1));
        assert_eq!(storage.count_old_sessions("screenshots", 30).unwrap(), 1);
        let second = storage.delete_old_sessions("screenshots", 30).unwrap();
        assert_eq!((second.deleted, second.left), (1, 0));
        assert!(!storage.config.screenshot_path.join("old").exists());
    }
}
