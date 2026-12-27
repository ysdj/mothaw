#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

pub const DEFAULT_LOG_MAX_BYTES: usize = 10 * 1024 * 1024;
const MIN_LOG_MAX_BYTES: usize = 256 * 1024;
pub const LOG_MAX_BYTES_ENV: &str = "YOUNG_ROUTER_LOG_MAX_BYTES";
pub const LOG_BACKUP_SEGMENTS_ENV: &str = "YOUNG_ROUTER_LOG_BACKUP_SEGMENTS";
#[allow(dead_code)]
pub const SERVICE_LOG_ENV: &str = "YOUNG_ROUTER_SERVICE_LOG";
const DEFAULT_LOG_BACKUP_SEGMENTS: usize = 2;
const MIN_LOG_BACKUP_SEGMENTS: usize = 1;
const MAX_LOG_BACKUP_SEGMENTS: usize = 8;

static ROTATION_LOCK: Mutex<()> = Mutex::new(());

fn adjacent(path: &Path, suffix: &str) -> PathBuf {
    let mut adjacent = path.as_os_str().to_os_string();
    adjacent.push(suffix);
    PathBuf::from(adjacent)
}

fn bounded_backup_segments(value: &str) -> usize {
    value
        .trim()
        .parse::<i128>()
        .map(|value| {
            value.clamp(
                MIN_LOG_BACKUP_SEGMENTS as i128,
                MAX_LOG_BACKUP_SEGMENTS as i128,
            ) as usize
        })
        .unwrap_or(DEFAULT_LOG_BACKUP_SEGMENTS)
}

pub fn log_backup_segments() -> usize {
    env::var(LOG_BACKUP_SEGMENTS_ENV)
        .map(|value| bounded_backup_segments(&value))
        .unwrap_or(DEFAULT_LOG_BACKUP_SEGMENTS)
}

pub fn log_max_bytes() -> usize {
    let Some(value) = env::var(LOG_MAX_BYTES_ENV).ok() else {
        return DEFAULT_LOG_MAX_BYTES;
    };
    let Ok(parsed) = value.trim().parse::<i128>() else {
        return DEFAULT_LOG_MAX_BYTES;
    };
    let floor = MIN_LOG_MAX_BYTES as i128;
    usize::try_from(parsed.max(floor)).unwrap_or(usize::MAX)
}

#[allow(dead_code)]
fn managed_stream_path(stream: &File) -> Option<PathBuf> {
    let configured = env::var(SERVICE_LOG_ENV).ok()?;
    let configured = configured.trim();
    if configured.is_empty() {
        return None;
    }
    let configured = PathBuf::from(configured);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let stream_details = stream.metadata().ok()?;
        let configured_details = fs::metadata(&configured).ok()?;
        if stream_details.dev() != configured_details.dev()
            || stream_details.ino() != configured_details.ino()
        {
            return None;
        }
        return Some(if configured.is_absolute() {
            configured
        } else {
            env::current_dir().ok()?.join(configured)
        });
    }
    #[cfg(not(unix))]
    {
        let _ = stream;
        None
    }
}

/// Write one console fragment to the managed service log under its byte cap.
///
/// A stream that is not the file named by ``YOUNG_ROUTER_SERVICE_LOG`` is a
/// plain writer and is left to its caller's usual buffering and rotation.
#[allow(dead_code)]
pub fn write_bounded_stream(
    stream: &mut File,
    data: impl AsRef<[u8]>,
    maximum_bytes: Option<usize>,
) -> std::io::Result<usize> {
    let data = data.as_ref();
    let Some(path) = managed_stream_path(stream) else {
        stream.write_all(data)?;
        return Ok(data.len());
    };
    let maximum = maximum_bytes.unwrap_or_else(log_max_bytes);
    let _guard = ROTATION_LOCK.lock().unwrap();
    hold_rotation_lock(&path, || {
        stream.flush()?;
        let size = stream.metadata()?.len() as usize;
        if size + data.len() > maximum {
            write_backup(&path, size, maximum, log_backup_segments())?;
            stream.set_len(0)?;
            stream.seek(SeekFrom::Start(0))?;
        }
        stream.write_all(data)?;
        stream.flush()?;
        Ok(())
    })?;
    Ok(data.len())
}

#[cfg(unix)]
fn hold_rotation_lock(
    path: &Path,
    operation: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let lock_path = adjacent(path, ".rotate.lock");
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    options.mode(0o600);
    let lock = options.open(&lock_path)?;
    unsafe {
        libc::flock(lock.as_raw_fd(), libc::LOCK_EX);
    }
    let result = operation();
    unsafe {
        libc::flock(lock.as_raw_fd(), libc::LOCK_UN);
    }
    result
}

#[cfg(not(unix))]
fn hold_rotation_lock(
    path: &Path,
    operation: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let _ = path;
    let _guard = ROTATION_LOCK.lock().unwrap();
    operation()
}

fn shift_backup_segments(path: &Path, segments: usize) {
    for index in (1..=segments).rev() {
        let current = adjacent(path, &format!(".{index}"));
        if index >= segments {
            let _ = fs::remove_file(current);
        } else {
            let next = adjacent(path, &format!(".{}", index + 1));
            let _ = fs::rename(current, next);
        }
    }
}

fn write_backup(path: &Path, size: usize, maximum: usize, segments: usize) -> std::io::Result<()> {
    let mut source = File::open(path)?;
    source.seek(SeekFrom::Start(size.saturating_sub(maximum) as u64))?;
    let mut tail = Vec::with_capacity(maximum);
    source.take(maximum as u64).read_to_end(&mut tail)?;
    shift_backup_segments(path, segments);
    let backup = adjacent(path, ".1");
    let temporary = adjacent(path, &format!(".1.rotate.{}.tmp", std::process::id()));
    let result = (|| {
        let mut target = File::create(&temporary)?;
        target.write_all(&tail)?;
        target.sync_all()?;
        drop(target);
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&temporary, &backup)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn append_bounded_log(
    path: &Path,
    data: &[u8],
    maximum_bytes: Option<usize>,
    backup_segments: Option<usize>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let maximum = maximum_bytes.unwrap_or_else(log_max_bytes);
    let segments = backup_segments
        .map(|value| value.clamp(MIN_LOG_BACKUP_SEGMENTS, MAX_LOG_BACKUP_SEGMENTS))
        .unwrap_or_else(log_backup_segments);
    let _guard = ROTATION_LOCK.lock().unwrap();
    hold_rotation_lock(path, || {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        let size = file.metadata()?.len() as usize;
        if size + data.len() > maximum {
            write_backup(path, size, maximum, segments)?;
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
        }
        file.seek(SeekFrom::End(0))?;
        file.write_all(data)?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap()
    }

    fn temporary() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.log");
        (dir, path)
    }

    fn append(path: &Path, text: &str, segments: usize) {
        append_bounded_log(path, text.as_bytes(), Some(400), Some(segments)).unwrap();
    }

    #[test]
    fn appends_keep_multiple_older_backup_segments() {
        let (_dir, path) = temporary();
        for index in 0..4 {
            append(&path, &format!("tail-{index}\n{}", "x".repeat(300)), 2);
        }
        let first = fs::read_to_string(adjacent(&path, ".1")).unwrap();
        let second = fs::read_to_string(adjacent(&path, ".2")).unwrap();
        assert!(first.contains("tail-"));
        assert!(second.contains("tail-"));
        assert_ne!(first, second);
        assert!(!adjacent(&path, ".3").exists());
    }

    #[test]
    fn environment_segment_bounds_match_the_original() {
        let _guard = env_lock();
        unsafe { env::set_var(LOG_BACKUP_SEGMENTS_ENV, "99") };
        assert_eq!(log_backup_segments(), 8);
        unsafe { env::set_var(LOG_BACKUP_SEGMENTS_ENV, "0") };
        assert_eq!(log_backup_segments(), 1);
        unsafe { env::set_var(LOG_BACKUP_SEGMENTS_ENV, "-3") };
        assert_eq!(log_backup_segments(), 1);
        unsafe { env::set_var(LOG_BACKUP_SEGMENTS_ENV, "abc") };
        assert_eq!(log_backup_segments(), 2);
        unsafe { env::remove_var(LOG_BACKUP_SEGMENTS_ENV) };
    }

    #[test]
    fn environment_maximum_has_the_original_floor() {
        let _guard = env_lock();
        unsafe { env::set_var(LOG_MAX_BYTES_ENV, "1024") };
        assert_eq!(log_max_bytes(), MIN_LOG_MAX_BYTES);
        unsafe { env::set_var(LOG_MAX_BYTES_ENV, "-5") };
        assert_eq!(log_max_bytes(), MIN_LOG_MAX_BYTES);
        unsafe { env::set_var(LOG_MAX_BYTES_ENV, "bad") };
        assert_eq!(log_max_bytes(), DEFAULT_LOG_MAX_BYTES);
        unsafe { env::remove_var(LOG_MAX_BYTES_ENV) };
    }

    #[test]
    fn adjacent_segments_are_appended_to_paths_without_extensions() {
        let (_dir, path) = temporary();
        let extensionless = path.with_file_name("server");
        append_bounded_log(&extensionless, &[b'x'; 300], Some(400), Some(2)).unwrap();
        append_bounded_log(&extensionless, &[b'y'; 300], Some(400), Some(2)).unwrap();

        assert!(extensionless.with_file_name("server.1").exists());
        assert!(!extensionless.with_file_name("server..1").exists());
    }

    #[test]
    fn explicit_segment_counts_are_clamped_like_the_original() {
        let (_dir, path) = temporary();
        for index in 0..12 {
            append_bounded_log(
                &path,
                format!("{index}-{}", "x".repeat(300)).as_bytes(),
                Some(400),
                Some(99),
            )
            .unwrap();
        }
        assert!(adjacent(&path, ".8").exists());
        assert!(!adjacent(&path, ".9").exists());

        let (_single_dir, single) = temporary();
        append_bounded_log(&single, &[b'a'; 300], Some(400), Some(0)).unwrap();
        append_bounded_log(&single, &[b'b'; 300], Some(400), Some(0)).unwrap();
        assert!(adjacent(&single, ".1").exists());
        assert!(!adjacent(&single, ".2").exists());
    }

    #[cfg(unix)]
    #[test]
    fn appended_logs_are_private() {
        let (_dir, path) = temporary();
        append_bounded_log(&path, b"line\n", Some(400), Some(2)).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn managed_streams_rotate_and_truncate_under_the_configured_cap() {
        let _guard = env_lock();
        let (_dir, path) = temporary();
        unsafe { env::set_var(SERVICE_LOG_ENV, &path) };
        let mut stream = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)
            .unwrap();
        write_bounded_stream(&mut stream, "a".repeat(300), Some(400)).unwrap();
        write_bounded_stream(&mut stream, "b".repeat(300), Some(400)).unwrap();
        unsafe { env::remove_var(SERVICE_LOG_ENV) };

        assert_eq!(fs::read(adjacent(&path, ".1")).unwrap(), b"a".repeat(300));
        assert_eq!(fs::read(&path).unwrap(), b"b".repeat(300));
    }

    #[test]
    fn unmanaged_streams_are_written_without_rotating_the_service_log() {
        let _guard = env_lock();
        let (_service_dir, service) = temporary();
        let (_other_dir, other) = temporary();
        fs::write(&service, b"existing").unwrap();
        unsafe { env::set_var(SERVICE_LOG_ENV, &service) };
        let mut stream = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&other)
            .unwrap();
        write_bounded_stream(&mut stream, "other-data", Some(4)).unwrap();
        unsafe { env::remove_var(SERVICE_LOG_ENV) };

        assert_eq!(fs::read(&other).unwrap(), b"other-data");
        assert_eq!(fs::read(&service).unwrap(), b"existing");
        assert!(!adjacent(&service, ".1").exists());
    }
}
