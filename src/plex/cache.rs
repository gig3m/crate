//! Disk cache layout, atomic writes and audio eviction.

/// Where a download is written before it's complete: `<file>.part`.
pub fn partial_path(dest: &std::path::Path) -> std::path::PathBuf {
    let mut name = dest.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".part");
    dest.with_file_name(name)
}

/// ~/.cache/crate (or $XDG_CACHE_HOME/crate).
pub fn cache_dir() -> std::path::PathBuf {
    let base = std::env::var("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache"));
    base.join("crate")
}

/// Where streamed tracks are cached: $CRATE_AUDIO_CACHE, else `audio_cache`
/// in config.toml, else ~/.cache/crate/audio.
pub fn audio_cache_dir() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        if let Some(d) = std::env::var_os("CRATE_AUDIO_CACHE").filter(|v| !v.is_empty()) {
            return d.into();
        }
        // `audio_cache = "/path"` in config.toml (e.g. a separate scratch drive).
        if let Some(d) = crate::theme::saved_audio_cache() {
            return d;
        }
        cache_dir().join("audio")
    })
    .clone()
}

/// Most (10 GiB) the streamed-track cache may hold before the least recently played
/// tracks go.
pub const AUDIO_CACHE_MAX: u64 = 10 << 30;

/// Delete cached tracks (`part-*`), least recently played first, until the
/// cache is under `max` bytes. Files used in the last hour stay. (An open
/// that races a delete re-downloads: see `open_cached`.) Downloads left
/// behind by a process that died (`part-<id>.part.<pid>.<n>`, pid gone)
/// go first. Returns (files, bytes) removed.
pub fn prune_audio_cache(dir: &std::path::Path, max: u64) -> (usize, u64) {
    let now = std::time::SystemTime::now();
    let age = |m: &std::fs::Metadata| m.modified().ok().and_then(|t| now.duration_since(t).ok()).unwrap_or_default();
    let (mut n, mut freed) = (0, 0);
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        // Only Crate's own: part-<id>[.<ext>].part.<pid>.<n>.
        let Some((head, rest)) = name.split_once(".part.") else { continue };
        let Some((pid, nth)) = rest.split_once('.') else { continue };
        if !head.starts_with("part-") || nth.parse::<u64>().is_err() {
            continue;
        }
        let Ok(pid) = pid.parse::<u32>() else { continue };
        let Some(m) = e.metadata().ok().filter(|m| m.is_file()) else { continue };
        // Its process is gone (a live owner keeps it however long it stalls).
        // The 10-minute floor guards a reused pid's fresh download.
        let dead = !std::path::Path::new(&format!("/proc/{pid}")).exists();
        if dead && age(&m) > std::time::Duration::from_secs(600) && std::fs::remove_file(e.path()).is_ok() {
            n += 1;
            freed += m.len();
        }
    }
    let mut files: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            // Downloads in progress are `part-<id>.part.<pid>.<n>`.
            if !name.starts_with("part-") || name.contains(".part.") {
                return None;
            }
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort_by_key(|f| f.0);
    for (when, len, path) in files {
        if total <= max {
            break;
        }
        if now.duration_since(when).is_ok_and(|age| age < std::time::Duration::from_secs(3600)) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
            freed += len;
            n += 1;
        }
    }
    (n, freed)
}

pub(super) fn art_cache_path(thumb: &str) -> std::path::PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    thumb.hash(&mut h);
    cache_dir().join("art").join(crate::account::scope()).join(format!("{:016x}.jpg", h.finish()))
}

/// Write via a temp file + rename so a crash never leaves a torn file.
pub(super) fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod audio_cache_tests {
    #[test]
    fn prunes_oldest_part_files_only() {
        let dir = std::env::temp_dir().join(format!("crate-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let day = std::time::Duration::from_secs(86400);
        let now = std::time::SystemTime::now();
        let me = std::process::id();
        let live = format!("part-5.flac.part.{me}.0");
        // 4294967 is above Linux's pid_max: never a live process.
        for (name, age_days, len) in [
            ("part-1.flac", 3, 100),
            ("part-2.flac", 2, 100),
            ("part-3.flac", 0, 100),
            ("part-4.flac.part.4294967.0", 5, 100),
            (live.as_str(), 9, 100),
            ("notes.part.2024.txt", 9, 100),
            ("art-1.jpg", 9, 100),
        ] {
            let p = dir.join(name);
            std::fs::write(&p, vec![0u8; len]).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(now - day * age_days).unwrap();
        }
        // The dead process's download goes; the live one's (however old)
        // and other files stay. Then 300 bytes of finished parts, cap 150:
        // the oldest goes, then the next; the fresh one stays though over.
        assert_eq!(super::prune_audio_cache(&dir, 150), (3, 300));
        let left: std::collections::BTreeSet<String> =
            std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into()).collect();
        let want: std::collections::BTreeSet<String> =
            ["art-1.jpg", "part-3.flac", live.as_str(), "notes.part.2024.txt"].into_iter().map(String::from).collect();
        assert_eq!(left, want);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
