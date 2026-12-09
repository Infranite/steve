use std::path::Path;

pub(crate) struct Space {
    pub free: u64,
    pub total: u64,
    pub inodes_free: Option<u64>,
    /// Physical filesystem / device identifier (e.g. `dev:16777234`), used to group roots on the
    /// same volume into one panel entry and deduplicate per-volume disk health checks.
    pub volume_id: String,
    /// OS mount point for this filesystem (e.g. `/`, `/mnt/data`).
    pub mount_point: String,
    /// Human-friendly volume label when distinguishable, else the mount point.
    pub volume_name: String,
}

#[cfg(target_os = "macos")]
fn resolve_mount_point(path: &std::ffi::CStr) -> Option<String> {
    let mut sfs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `sfs` is written by `statfs` before being read.
    if unsafe { libc::statfs(path.as_ptr(), sfs.as_mut_ptr()) } != 0 {
        return None;
    }
    let sfs = unsafe { sfs.assume_init() };
    // SAFETY: kernel writes a NUL-terminated string inside `f_mntonname`.
    let raw = unsafe { std::ffi::CStr::from_ptr(sfs.f_mntonname.as_ptr()) };
    let mount = raw.to_string_lossy().into_owned();
    (!mount.is_empty()).then_some(mount)
}

#[cfg(any(target_os = "linux", test))]
#[allow(dead_code)]
fn resolve_mount_point_from_mountinfo(
    data: &str,
    major: u64,
    minor: u64,
    dir: &Path,
) -> Option<String> {
    let target_dev = format!("{major}:{minor}");
    let mut best_by_dev: Option<String> = None;
    let mut best_by_prefix: Option<(usize, String)> = None;
    let dir_str = dir.to_string_lossy();
    for line in data.lines() {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(' ');
        let Some(_id) = fields.next() else {
            continue;
        };
        let Some(_parent) = fields.next() else {
            continue;
        };
        let Some(dev) = fields.next() else {
            continue;
        };
        let Some(_root) = fields.next() else {
            continue;
        };
        let Some(mount) = fields.next() else {
            continue;
        };
        if mount.is_empty() {
            continue;
        }
        let unescaped = mount.replace("\\040", " ").replace("\\011", "\t");
        if dev == target_dev
            && best_by_dev
                .as_ref()
                .is_none_or(|b| unescaped.len() < b.len())
        {
            best_by_dev = Some(unescaped.clone());
        }
        let prefix_matches = unescaped == "/"
            || dir_str == unescaped
            || dir_str
                .strip_prefix(&unescaped)
                .is_some_and(|rest| rest.starts_with('/'));
        if prefix_matches
            && best_by_prefix
                .as_ref()
                .is_none_or(|(len, _)| unescaped.len() > *len)
        {
            best_by_prefix = Some((unescaped.len(), unescaped));
        }
    }
    best_by_dev.or_else(|| best_by_prefix.map(|(_, m)| m))
}

#[cfg(target_os = "linux")]
fn resolve_mount_point(_path: &std::ffi::CStr, dev: u64, dir: &Path) -> Option<String> {
    let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let major = libc::major(dev as _) as u64;
    let minor = libc::minor(dev as _) as u64;
    resolve_mount_point_from_mountinfo(&info, major, minor, dir)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn resolve_mount_point(_path: &std::ffi::CStr) -> Option<String> {
    None
}

fn friendly_volume_name(mount_point: &str) -> String {
    if let Some(rest) = mount_point.strip_prefix("/Volumes/")
        && let Some(label) = rest.split('/').next()
        && !label.is_empty()
    {
        return label.to_string();
    }
    mount_point.to_string()
}

/// Filesystem space available to an unprivileged writer; absent if the OS cannot report it.
/// Advisory: another process may take the space before the journal writes.
pub(crate) fn measure(dir: &Path) -> Option<Space> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `st` is written by statvfs before it is read.
    if unsafe { libc::statvfs(path.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    let st = unsafe { st.assume_init() };
    let dev = std::fs::metadata(dir).ok().map(|meta| meta.dev());
    #[cfg(target_os = "linux")]
    let mount_point = dev
        .and_then(|d| resolve_mount_point(&path, d, dir))
        .unwrap_or_else(|| "/".to_string());
    #[cfg(not(target_os = "linux"))]
    let mount_point = resolve_mount_point(&path).unwrap_or_else(|| "/".to_string());
    let volume_id = match dev {
        Some(d) => format!("dev:{d}"),
        None => format!("mount:{mount_point}"),
    };
    let volume_name = friendly_volume_name(&mount_point);
    #[allow(clippy::unnecessary_cast)] // the field types differ between platforms
    Some(Space {
        free: (st.f_bavail as u64).saturating_mul(st.f_frsize as u64),
        total: (st.f_blocks as u64).saturating_mul(st.f_frsize as u64),
        inodes_free: Some(st.f_favail as u64),
        volume_id,
        mount_point,
        volume_name,
    })
}

pub(crate) fn free_bytes(dir: &Path) -> Option<u64> {
    measure(dir).map(|space| space.free)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_dirs_on_same_filesystem_report_identical_volume_identity() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("alpha");
        let b = dir.path().join("beta");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let sa = measure(&a).expect("space for alpha");
        let sb = measure(&b).expect("space for beta");
        assert_eq!(sa.volume_id, sb.volume_id);
        assert_eq!(sa.mount_point, sb.mount_point);
        assert_eq!(sa.volume_name, sb.volume_name);
        assert!(sa.total > 0);
        assert!(sa.free <= sa.total);
    }

    #[test]
    fn friendly_volume_name_extracts_external_volume_label() {
        assert_eq!(
            friendly_volume_name("/Volumes/Macintosh_HD/"),
            "Macintosh_HD"
        );
        assert_eq!(friendly_volume_name("/mnt/data"), "/mnt/data");
        assert_eq!(friendly_volume_name("/"), "/");
    }

    #[test]
    fn mountinfo_parser_skips_blank_lines_and_enforces_slash_boundary() {
        let data = "\n\
10 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
short line\n\
11 10 8:2 / /mnt/data rw - ext4 /dev/sdb1 rw\n\
12 10 8:3 / /mnt/database rw - ext4 /dev/sdc1 rw\n";
        assert_eq!(
            resolve_mount_point_from_mountinfo(data, 99, 99, Path::new("/mnt/database/sub")),
            Some("/mnt/database".into())
        );
        // `/mnt/data` must NOT match `/mnt/data2/file` when falling back to prefix match.
        assert_eq!(
            resolve_mount_point_from_mountinfo(data, 99, 99, Path::new("/mnt/data2/file")),
            Some("/".into())
        );
        assert_eq!(
            resolve_mount_point_from_mountinfo(data, 99, 99, Path::new("/mnt/data/file")),
            Some("/mnt/data".into())
        );
        // Exact device match still works even after blank/short lines.
        assert_eq!(
            resolve_mount_point_from_mountinfo(data, 8, 2, Path::new("/anywhere")),
            Some("/mnt/data".into())
        );
    }
}
