//! Linux: list directories through an open fd and stat each entry relative
//! to it (`fstatat(dirfd, name)`), so the kernel resolves one name per entry
//! instead of the whole path from the root.
//!
//! A directory's fd is shared (`Arc<DirFd>`) with the tasks that walk its
//! subdirectories, which open themselves with `openat(parent, name)` and then
//! drop their reference. Pending tasks keep their parent's fd open, so the
//! number of fds the walk holds is capped (see `may_share`): past the cap, or
//! once an open has hit EMFILE/ENFILE, subdirectories open by full path.
//!
//! The only `unsafe` code is in the small syscall wrappers at the bottom.

use std::cell::Cell;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crate::platform::StatFields;

#[cfg(not(target_env = "gnu"))]
use libc::{fstat, fstatat, stat as stat_t};
#[cfg(target_env = "gnu")]
use libc::{fstat64 as fstat, fstatat64 as fstatat, stat64 as stat_t};

/// Walker fds open right now, in every walk of this process.
static OPEN_FDS: AtomicUsize = AtomicUsize::new(0);
/// Set once an open fails with EMFILE/ENFILE: stop keeping fds for children.
static FD_PRESSURE: AtomicBool = AtomicBool::new(false);

/// How often an open that hit EMFILE/ENFILE is retried, yielding in between
/// so other threads can finish their directories and close fds.
const EMFILE_RETRIES: usize = 64;

/// An open directory. Counted in `OPEN_FDS` while it lives.
pub struct DirFd(OwnedFd);

impl DirFd {
    fn new(fd: OwnedFd) -> Self {
        OPEN_FDS.fetch_add(1, Ordering::Relaxed);
        DirFd(fd)
    }

    fn raw(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Drop for DirFd {
    fn drop(&mut self) {
        OPEN_FDS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// How a directory task opens (or, if that fails, stats) its directory.
pub enum At {
    /// By its full path (a root, or when no parent fd was kept).
    Path,
    /// By name, relative to its parent's open fd.
    Parent(Arc<DirFd>, CString),
}

/// Whether a directory being listed may keep its fd for its subdirectories
/// to open from. Keeps the walk's fds under half of those still free when
/// it starts (and at most 4096), so the plain per-directory fds always have
/// room: with fds to spare for no more than that, nothing is kept and each
/// directory opens by full path, as without this module.
pub fn may_share() -> bool {
    static BUDGET: OnceLock<usize> = OnceLock::new();
    let budget = *BUDGET.get_or_init(|| {
        let free = nofile_soft_limit().saturating_sub(fds_in_use());
        (free / 2).min(4096)
    });
    !FD_PRESSURE.load(Ordering::Relaxed) && OPEN_FDS.load(Ordering::Relaxed) < budget
}

// How many fds the process has open, not counting the one used to look.
fn fds_in_use() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, |d| d.count().saturating_sub(1))
}

/// A directory's `stat`, as the walker needs it.
pub struct Stat(stat_t);

impl Stat {
    pub fn is_dir(&self) -> bool {
        self.0.st_mode & libc::S_IFMT == libc::S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.0.st_mode & libc::S_IFMT == libc::S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.0.st_mode & libc::S_IFMT == libc::S_IFLNK
    }

    // The casts only widen or reinterpret: the field types differ by arch.
    #[allow(clippy::unnecessary_cast)]
    pub fn fields(&self) -> StatFields {
        let st = &self.0;
        StatFields {
            len: st.st_size as u64,
            blksize: st.st_blksize as u64,
            blocks: st.st_blocks as u64,
            ino: st.st_ino as u64,
            dev: st.st_dev as u64,
            mtime: st.st_mtime as i64,
            atime: st.st_atime as i64,
            ctime: st.st_ctime as i64,
        }
    }
}

fn path_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn is_out_of_fds(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
}

/// Open the directory `at` names (`path` is its full path). `follow`: follow
/// it if it is a symlink (a root, or a link under `-L`). Fails with ENOTDIR
/// or ELOOP for anything that isn't a directory, without opening it.
pub fn open_dir(at: &At, path: &Path, follow: bool) -> io::Result<DirFd> {
    let mut flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    if !follow {
        flags |= libc::O_NOFOLLOW;
    }
    let path_c;
    let (dirfd, name) = match at {
        At::Path => {
            path_c = path_cstring(path)?;
            (libc::AT_FDCWD, path_c.as_c_str())
        }
        At::Parent(parent, name) => (parent.raw(), name.as_c_str()),
    };
    let mut retries = 0;
    loop {
        match sys_openat(dirfd, name, flags) {
            Ok(fd) => return Ok(DirFd::new(fd)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if is_out_of_fds(&e) && retries < EMFILE_RETRIES => {
                FD_PRESSURE.store(true, Ordering::Relaxed);
                retries += 1;
                std::thread::yield_now();
            }
            Err(e) => return Err(e),
        }
    }
}

/// Stat what `at` names, for when `open_dir` failed: it may be a file, a
/// broken link, or a directory we can't read.
pub fn stat_at(at: &At, path: &Path, follow: bool) -> io::Result<Stat> {
    match at {
        At::Path => sys_fstatat(libc::AT_FDCWD, &path_cstring(path)?, follow),
        At::Parent(parent, name) => sys_fstatat(parent.raw(), name, follow),
    }
}

pub fn fstat_dir(dir: &DirFd) -> io::Result<Stat> {
    sys_fstat(dir.raw())
}

/// Stat the entry `name` of `dir`.
pub fn stat_entry(dir: &DirFd, name: &CStr, follow: bool) -> io::Result<Stat> {
    sys_fstatat(dir.raw(), name, follow)
}

/// One directory entry. Its name lives in `Listing::names`.
pub struct RawEntry {
    name_start: usize,
    name_end: usize, // just past the NUL
    pub d_type: u8,
    pub ino: u64,
}

/// A directory's entries ("." and ".." left out), names packed in one buffer.
#[derive(Default)]
pub struct Listing {
    names: Vec<u8>,
    pub entries: Vec<RawEntry>,
}

impl Listing {
    pub fn name(&self, e: &RawEntry) -> &CStr {
        // Only `read_entries` builds entries, each over one NUL-terminated name.
        CStr::from_bytes_with_nul(&self.names[e.name_start..e.name_end]).unwrap()
    }
}

const DIRENT_BUF_SIZE: usize = 32 * 1024;

thread_local! {
    // getdents64 buffer, reused per thread instead of allocated per directory.
    static DIRENT_BUF: Cell<Option<Box<[u8]>>> = const { Cell::new(None) };
}

/// Read every entry of `dir`. On error, returns the entries read so far and
/// the error. `on_interrupt` sees each EINTR before the read is retried.
pub fn read_entries(
    dir: &DirFd,
    mut on_interrupt: impl FnMut(&io::Error),
) -> (Listing, Option<io::Error>) {
    let mut buf = DIRENT_BUF
        .take()
        .unwrap_or_else(|| vec![0; DIRENT_BUF_SIZE].into_boxed_slice());
    let mut listing = Listing::default();
    let error = loop {
        let n = match sys_getdents64(dir.raw(), &mut buf) {
            Ok(0) => break None,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                on_interrupt(&e);
                continue;
            }
            Err(e) => break Some(e),
        };
        parse_dirents(&buf[..n], &mut listing);
    };
    DIRENT_BUF.set(Some(buf));
    (listing, error)
}

// `struct linux_dirent64` field offsets: u64 d_ino, i64 d_off,
// u16 d_reclen, u8 d_type, then the NUL-terminated name.
const D_RECLEN: usize = 16;
const D_TYPE: usize = 18;
const D_NAME: usize = 19;

fn parse_dirents(mut buf: &[u8], listing: &mut Listing) {
    while buf.len() > D_NAME {
        let reclen = u16::from_ne_bytes([buf[D_RECLEN], buf[D_RECLEN + 1]]) as usize;
        if reclen <= D_NAME || reclen > buf.len() {
            break; // Never happens with a sane kernel.
        }
        let record = &buf[..reclen];
        buf = &buf[reclen..];
        let name_area = &record[D_NAME..];
        let Some(len) = name_area.iter().position(|&b| b == 0) else {
            continue;
        };
        let name = &name_area[..len];
        if name == b"." || name == b".." {
            continue;
        }
        let name_start = listing.names.len();
        listing.names.extend_from_slice(&name_area[..=len]);
        listing.entries.push(RawEntry {
            name_start,
            name_end: listing.names.len(),
            d_type: record[D_TYPE],
            ino: u64::from_ne_bytes(record[..8].try_into().unwrap()),
        });
    }
}

fn nofile_soft_limit() -> usize {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return 1024;
    }
    usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX)
}

/* ------------------------------ syscall wrappers --------------------------- */

fn sys_openat(dirfd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: `name` is NUL-terminated and outlives the call; `dirfd` is
    // AT_FDCWD or an fd the caller keeps open for the call.
    let fd = unsafe { libc::openat(dirfd, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new fd that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn sys_fstatat(dirfd: RawFd, name: &CStr, follow: bool) -> io::Result<Stat> {
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    let mut st = std::mem::MaybeUninit::<stat_t>::uninit();
    // SAFETY: `name` is NUL-terminated, `st` is writable and big enough, and
    // `dirfd` is AT_FDCWD or an fd the caller keeps open for the call.
    if unsafe { fstatat(dirfd, name.as_ptr(), st.as_mut_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatat succeeded, so it filled in `st`.
    Ok(Stat(unsafe { st.assume_init() }))
}

fn sys_fstat(fd: RawFd) -> io::Result<Stat> {
    let mut st = std::mem::MaybeUninit::<stat_t>::uninit();
    // SAFETY: `st` is writable and big enough; `fd` is open for the call.
    if unsafe { fstat(fd, st.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstat succeeded, so it filled in `st`.
    Ok(Stat(unsafe { st.assume_init() }))
}

/// Fill `buf` with `linux_dirent64` records; returns the bytes written, 0 at
/// the end of the directory.
fn sys_getdents64(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: the kernel writes at most `buf.len()` bytes into `buf`; `fd`
    // is open for the call.
    let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_dirents_skips_dot_entries_and_keeps_raw_names() {
        fn record(ino: u64, d_type: u8, name: &[u8]) -> Vec<u8> {
            let reclen = (D_NAME + name.len() + 1).div_ceil(8) * 8;
            let mut r = vec![0u8; reclen];
            r[..8].copy_from_slice(&ino.to_ne_bytes());
            r[D_RECLEN..D_RECLEN + 2].copy_from_slice(&(reclen as u16).to_ne_bytes());
            r[D_TYPE] = d_type;
            r[D_NAME..D_NAME + name.len()].copy_from_slice(name);
            r
        }
        let mut buf = Vec::new();
        buf.extend(record(1, libc::DT_DIR, b"."));
        buf.extend(record(2, libc::DT_DIR, b".."));
        buf.extend(record(7, libc::DT_REG, b"a\xffb"));
        buf.extend(record(9, libc::DT_LNK, b"..x"));
        let mut listing = Listing::default();
        parse_dirents(&buf, &mut listing);
        let got: Vec<_> = listing
            .entries
            .iter()
            .map(|e| (listing.name(e).to_bytes().to_vec(), e.d_type, e.ino))
            .collect();
        assert_eq!(
            got,
            vec![
                (b"a\xffb".to_vec(), libc::DT_REG, 7),
                (b"..x".to_vec(), libc::DT_LNK, 9),
            ]
        );
    }
}
