use std::cmp::Ordering;
use std::fs;
use std::io::Error;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use crate::node::Node;
use crate::progress::ORDERING;
use crate::progress::Operation;
use crate::progress::PAtomicInfo;
use crate::progress::RuntimeErrors;
use crate::utils::is_filtered_out_due_to_file_time;
use crate::utils::is_filtered_out_due_to_invert_regex;
use crate::utils::is_filtered_out_due_to_regex;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use regex::Regex;
use std::path::Path;
use std::path::PathBuf;

use std::collections::HashSet;

use rustc_hash::{FxHashMap, FxHashSet};
#[cfg(shared_extents)]
use std::collections::BTreeMap;
#[cfg(not(shared_extents))]
use std::num::NonZeroU64;

use crate::node::build_node;
use std::fs::DirEntry;

#[cfg(target_os = "linux")]
use crate::dir_fd;
use crate::node::FileTime;
use crate::platform::{
    MetadataTuple, SharedBlocks, get_metadata, get_shared_blocks, tuple_from_metadata,
};

#[derive(Debug)]
pub enum Operator {
    Equal = 0,
    LessThan = 1,
    GreaterThan = 2,
}

pub struct WalkData<'a> {
    pub ignore_directories: HashSet<PathBuf>,
    pub filter_regex: &'a [Regex],
    pub invert_filter_regex: &'a [Regex],
    pub allowed_filesystems: HashSet<u64>,
    pub filter_modified_time: Option<(Operator, i64)>,
    pub filter_accessed_time: Option<(Operator, i64)>,
    pub filter_changed_time: Option<(Operator, i64)>,
    pub use_apparent_size: bool,
    pub by_filecount: bool,
    pub by_filetime: &'a Option<FileTime>,
    pub ignore_hidden: bool,
    pub follow_links: bool,
    pub progress_data: Arc<PAtomicInfo>,
    pub errors: Arc<Mutex<RuntimeErrors>>,
    // True iff any of the filter-style WalkData fields (ignore_directories,
    // allowed_filesystems, filter_*_time, filter_regex, invert_filter_regex)
    // would do work in `ignore_file`. Computed once in main.rs so the hot
    // path in `process_entry` can skip the function call entirely when no
    // filter flags are set.
    pub has_any_filter: bool,
    // `--shared-blocks`: collects the `SharedBlocks` of each file that shares
    // blocks so `clean_inodes` can count blocks shared between files (clones)
    // only once. Kept out of `Node` so it costs nothing when the flag is off.
    // main.rs leaves it `None` for modes where it means nothing (apparent
    // size, counts, times).
    pub shared_blocks: Option<Mutex<SharedMap>>,
}

// The `SharedBlocks` of files that share blocks, by (inode, device).
pub type SharedMap = FxHashMap<(u64, u64), SharedBlocks>;

// Shared blocks already counted: (device, clone id) pairs.
#[cfg(not(shared_extents))]
type CountedShared = FxHashSet<(u64, NonZeroU64)>;
// Device byte ranges already counted, per device: start -> end, disjoint.
#[cfg(shared_extents)]
type CountedShared = FxHashMap<u64, BTreeMap<u64, u64>>;

// Per-directory bookkeeping used during the parallel walk. Each directory gets
// one `PendingDir`. Subdirectory tasks hold an `Arc` back to their parent so
// they can push their finished `Node` into the parent's `children` and
// decrement `pending`. When `pending` reaches zero the directory is ready to
// be built and handed up to its own parent.
struct PendingDir {
    dir: PathBuf,
    depth: usize,
    is_symlink: bool,
    parent: Option<Arc<PendingDir>>,
    // Starts at 1 for the directory itself; incremented per spawned
    // subdirectory task. Each completion decrements by 1. Reaching 0
    // means this directory and all descendants are done.
    pending: AtomicUsize,
    children: Mutex<Vec<Node>>,
    // Cached stat for this directory, set once at `walk_dir` entry and
    // consumed at `finalize_chain`. Avoids a second stat per directory
    // (one for the is_dir/is_file branching, one to build the Node).
    // We cache the parsed `MetadataTuple` rather than `std::fs::Metadata`
    // Just the info we need, ~120 B/dir smaller, and `Copy`.
    // `None` means the stat failed (broken symlink, raced deletion, ...).
    cached_metadata: OnceLock<Option<MetadataTuple>>,
}

// How a directory task gets at its directory and its entries.
enum Opener {
    // `std::fs`: `read_dir`, and a stat by full path per entry. The walker
    // everywhere but Linux.
    Std,
    // Linux: an open directory fd, and a stat relative to it per entry.
    #[cfg(target_os = "linux")]
    Fd(dir_fd::At),
}

fn root_opener() -> Opener {
    #[cfg(target_os = "linux")]
    return Opener::Fd(dir_fd::At::Path);
    #[cfg(not(target_os = "linux"))]
    Opener::Std
}

pub fn walk_it(dirs: HashSet<PathBuf>, walk_data: &WalkData) -> Vec<Node> {
    walk_roots(dirs, walk_data, root_opener)
}

fn walk_roots(
    dirs: HashSet<PathBuf>,
    walk_data: &WalkData,
    root_opener: fn() -> Opener,
) -> Vec<Node> {
    // FxHash is substantially faster than std's default SipHash on small
    // primitive keys. DoS resistance is irrelevant here; the keys are
    // (inode, device) pairs from the filesystem, not user input.
    let mut inodes: FxHashSet<(u64, u64)> = FxHashSet::default();
    let mut counted = CountedShared::default();
    let mut top_level_nodes: Vec<Node> = Vec::new();

    for d in dirs {
        walk_data.progress_data.clear_state(&d);

        // A root passed on the command line that *is* a symlink-to-dir gets
        // followed regardless of `follow_links`. This preserves the existing
        // behavior.
        let root_is_symlink = fs::symlink_metadata(&d)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);

        // Synthetic outer parent above the root. Lets `finalize_chain` build
        // the root's Node via the same code path as every other directory: it
        // pushes the finished root Node into `outer.children`, then bubbles
        // one more time and stops at outer's `parent: None` early-return
        // before any further build_node call. We drain `outer.children`
        // afterwards.
        let outer = Arc::new(PendingDir {
            dir: PathBuf::new(),
            depth: 0,
            is_symlink: false,
            parent: None,
            pending: AtomicUsize::new(1),
            children: Mutex::new(Vec::new()),
            cached_metadata: OnceLock::new(),
        });
        let root = Arc::new(PendingDir {
            dir: d,
            depth: 0,
            is_symlink: root_is_symlink,
            parent: Some(outer.clone()),
            // Sentinel +1: ensures subdirectory tasks can't bubble through
            // finalize_chain until the root's own scan is done.
            pending: AtomicUsize::new(1),
            children: Mutex::new(Vec::new()),
            cached_metadata: OnceLock::new(),
        });

        // Single scope per root: all descendant work runs as flat tasks inside
        // it, so stack depth is O(1) regardless of tree depth.
        rayon::scope(|s| {
            let opener = root_opener();
            s.spawn(move |s| walk_dir(s, root, opener, walk_data));
        });

        walk_data
            .progress_data
            .state
            .store(Operation::PREPARING, ORDERING);

        let shared = walk_data
            .shared_blocks
            .as_ref()
            .map(|m| std::mem::take(&mut *m.lock().unwrap()))
            .unwrap_or_default();
        let mut outer_children = std::mem::take(&mut *outer.children.lock().unwrap());
        if let Some(node) = outer_children.pop()
            && let Some(cleaned) = clean_inodes(node, &mut inodes, &mut counted, &shared, walk_data)
        {
            top_level_nodes.push(cleaned);
        }
    }
    top_level_nodes
}

// Remove files which have the same inode, we don't want to double count them.
// This applies to apparent size (`-s`) too, matching GNU `du -b`.
// Likewise, under `--shared-blocks`, subtract the blocks a file shares with a
// file already counted (clones); the first file visited owns them.
fn clean_inodes(
    x: Node,
    inodes: &mut FxHashSet<(u64, u64)>,
    counted: &mut CountedShared,
    shared: &SharedMap,
    walk_data: &WalkData,
) -> Option<Node> {
    if let Some(id) = x.inode_device
        && !inodes.insert(id)
    {
        return None;
    }

    let own_size = match x.inode_device.and_then(|id| Some((id.1, shared.get(&id)?))) {
        Some((dev, blocks)) => x
            .size
            .saturating_sub(already_counted(blocks, x.size, dev, counted)),
        None => x.size,
    };

    // Sort Nodes so iteration order is predictable
    let mut tmp: Vec<_> = x.children;
    tmp.sort_by(sort_by_inode);
    let new_children: Vec<_> = tmp
        .into_iter()
        .filter_map(|c| clean_inodes(c, inodes, counted, shared, walk_data))
        .collect();

    let actual_size = if walk_data.by_filetime.is_some() {
        // If by_filetime is Some, directory 'size' is the maximum filetime among child files instead of disk size
        new_children
            .iter()
            .map(|c| c.size)
            .chain(std::iter::once(x.size))
            .max()
            .unwrap_or(0)
    } else {
        // If by_filetime is None, directory 'size' is the sum of disk sizes or file counts of child files
        own_size + new_children.iter().map(|c| c.size).sum::<u64>()
    };

    Some(Node {
        name: x.name,
        size: actual_size,
        children: new_children,
        inode_device: x.inode_device,
        depth: x.depth,
    })
}

// How many bytes of `x` another file has already been charged for.
// A full clone of a file already counted shares all of its blocks.
#[cfg(not(shared_extents))]
fn already_counted(blocks: &SharedBlocks, size: u64, dev: u64, counted: &mut CountedShared) -> u64 {
    match *blocks {
        Some(clone_id) if !counted.insert((dev, clone_id)) => size,
        _ => 0,
    }
}

#[cfg(shared_extents)]
fn already_counted(
    blocks: &SharedBlocks,
    _size: u64,
    dev: u64,
    counted: &mut CountedShared,
) -> u64 {
    let ranges = counted.entry(dev).or_default();
    blocks.iter().map(|&(s, e)| count_range(ranges, s, e)).sum()
}

// Marks the device byte range `[start, end)` as counted and returns how many
// of its bytes had been counted already. Works on byte ranges rather than
// whole extents because two clones can split the same blocks into
// differently sized extents once either of them is partly rewritten.
#[cfg(shared_extents)]
fn count_range(ranges: &mut BTreeMap<u64, u64>, start: u64, end: u64) -> u64 {
    // The first range that can touch ours is the last one starting at or
    // before `start`, if it reaches `start`; the rest start inside ours.
    let from = ranges
        .range(..=start)
        .next_back()
        .filter(|&(_, &e)| e >= start)
        .map_or(start, |(&s, _)| s);
    let touching: Vec<(u64, u64)> = ranges.range(from..=end).map(|(&s, &e)| (s, e)).collect();

    // Merge everything touching into one range so the map stays small.
    let (mut merged_start, mut merged_end) = (start, end);
    let mut already_counted = 0;
    for (s, e) in touching {
        already_counted += e.min(end).saturating_sub(s.max(start));
        merged_start = merged_start.min(s);
        merged_end = merged_end.max(e);
        ranges.remove(&s);
    }
    ranges.insert(merged_start, merged_end);
    already_counted
}

fn sort_by_inode(a: &Node, b: &Node) -> std::cmp::Ordering {
    // Sorting by inode is quicker than by sorting by name/size
    match (a.inode_device, b.inode_device) {
        (Some(x), Some(y)) => {
            if x.0 != y.0 {
                x.0.cmp(&y.0)
            } else if x.1 != y.1 {
                x.1.cmp(&y.1)
            } else {
                a.name.cmp(&b.name)
            }
        }
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => a.name.cmp(&b.name),
    }
}

// Check if `path` is inside ignored directory
fn is_ignored_path(path: &Path, walk_data: &WalkData) -> bool {
    if walk_data.ignore_directories.contains(path) {
        return true;
    }

    // Entry is inside an ignored absolute path.
    // Absolute paths should be canonicalized before being added to
    // `WalkData.ignore_directories`. Canonicalize `path` at most once
    // (and only if there is at least one absolute ignore path), instead
    // of re-canonicalizing inside the loop per ignored entry.
    let mut absolute_entry_path: Option<PathBuf> = None;
    for ignored_path in walk_data.ignore_directories.iter() {
        if !ignored_path.is_absolute() {
            continue;
        }
        let canon = absolute_entry_path
            .get_or_insert_with(|| std::fs::canonicalize(path).unwrap_or_default());
        if canon.starts_with(ignored_path) {
            return true;
        }
    }

    false
}

// Predicate for whether `ignore_file`'s filter checks would consult any
// `MetadataTuple` field (dev or m/a/c times). Path-only filters (regex,
// `--ignore-directory`) don't need a stat.
fn filter_needs_metadata(walk_data: &WalkData) -> bool {
    !walk_data.allowed_filesystems.is_empty()
        || walk_data.filter_accessed_time.is_some()
        || walk_data.filter_modified_time.is_some()
        || walk_data.filter_changed_time.is_some()
}

// `metadata` is the entry's pre-fetched stat tuple (or `None` if nothing
// here would have needed it). The caller fetches it once and threads it
// through to `build_node` afterwards, so we never stat the same file
// twice on a filter-active walk.
fn ignore_file(
    entry: &impl WalkEntry,
    path: &Path,
    kind: Kind,
    metadata: Option<&MetadataTuple>,
    walk_data: &WalkData,
) -> bool {
    // `is_ignored_path` is a no-op when no ignore dirs are configured, but the
    // guard still pays off: it skips the HashSet hash+probe on every entry.
    if !walk_data.ignore_directories.is_empty() && is_ignored_path(path, walk_data) {
        return true;
    }

    let is_dot_file = entry.is_hidden();

    if !walk_data.allowed_filesystems.is_empty()
        && let Some((_size, Some((_id, dev)), _gunk)) = metadata
        && !walk_data.allowed_filesystems.contains(dev)
    {
        return true;
    }

    // The cheap Windows metadata path has no volume serial. Only a followed
    // link (symlink, junction, mounted folder) can lead to another volume, so
    // look the serial up for those.
    #[cfg(target_family = "windows")]
    if !walk_data.allowed_filesystems.is_empty()
        && walk_data.follow_links
        && kind.symlink
        && crate::platform::get_volume_serial(path)
            .is_some_and(|dev| !walk_data.allowed_filesystems.contains(&dev))
    {
        return true;
    }

    let has_time_filter = walk_data.filter_accessed_time.is_some()
        || walk_data.filter_modified_time.is_some()
        || walk_data.filter_changed_time.is_some();

    // `kind`, from the entry's d_type, already tells us whether this is a
    // regular file. For symlinks we still need one stat that follows the
    // link to match the previous behavior so do it at most once and cache it.
    let is_file_for_filter = kind.file || (kind.symlink && entry.target_is_file(path));

    if has_time_filter
        && let Some((_, _, (modified_time, accessed_time, changed_time))) = metadata
        && is_file_for_filter
        && [
            (&walk_data.filter_modified_time, *modified_time),
            (&walk_data.filter_accessed_time, *accessed_time),
            (&walk_data.filter_changed_time, *changed_time),
        ]
        .iter()
        .any(|(filter_time, actual_time)| {
            is_filtered_out_due_to_file_time(filter_time, *actual_time)
        })
    {
        return true;
    }

    // Keeping `walk_data.filter_regex.is_empty()` is important for performance reasons, it stops unnecessary work
    if !walk_data.filter_regex.is_empty()
        && is_file_for_filter
        && is_filtered_out_due_to_regex(walk_data.filter_regex, path)
    {
        return true;
    }

    if !walk_data.invert_filter_regex.is_empty()
        && is_file_for_filter
        && is_filtered_out_due_to_invert_regex(walk_data.invert_filter_regex, path)
    {
        return true;
    }

    is_dot_file && walk_data.ignore_hidden
}

// Whether `pending`'s (inode, device) matches one of its ancestors'. Every
// ancestor cached its stat before spawning children, so this walks the parent
// chain without locks or syscalls. Only called for followed symlinks, the
// only way into a loop.
fn is_ancestor(pending: &PendingDir, tuple: Option<MetadataTuple>) -> bool {
    let Some(id) = tuple.and_then(|t| t.1) else {
        return false;
    };
    let mut ancestor = pending.parent.as_deref();
    while let Some(a) = ancestor {
        if a.cached_metadata.get().copied().flatten().and_then(|t| t.1) == Some(id) {
            return true;
        }
        ancestor = a.parent.as_deref();
    }
    false
}

// An entry's type, from its d_type (or a stat where there is none).
#[derive(Clone, Copy)]
struct Kind {
    dir: bool,
    file: bool,
    symlink: bool,
}

// A directory entry, as `process_entry` sees it, for either `Opener`.
trait WalkEntry {
    // The entry's full path, which its Node is named by.
    fn path(&self, dir: &Path) -> PathBuf;
    fn kind(&self) -> Option<Kind>;
    // Dot-files, including ones whose names aren't valid UTF-8.
    fn is_hidden(&self) -> bool;
    // `path` is the entry's full path, for the NTFS check.
    fn metadata(&self, path: &Path, use_apparent_size: bool, follow: bool)
    -> Option<MetadataTuple>;
    // Whether the entry, followed if it is a link, is a regular file.
    fn target_is_file(&self, path: &Path) -> bool;
    #[cfg(target_family = "unix")]
    fn ino(&self) -> u64;
    // How the task that walks this subdirectory gets at it.
    fn child_opener(&self) -> Opener;
}

impl WalkEntry for DirEntry {
    fn path(&self, _dir: &Path) -> PathBuf {
        DirEntry::path(self)
    }

    fn kind(&self) -> Option<Kind> {
        let t = self.file_type().ok()?;
        Some(Kind {
            dir: t.is_dir(),
            file: t.is_file(),
            symlink: t.is_symlink(),
        })
    }

    fn is_hidden(&self) -> bool {
        self.file_name().as_encoded_bytes().starts_with(b".")
    }

    fn metadata(
        &self,
        path: &Path,
        use_apparent_size: bool,
        follow: bool,
    ) -> Option<MetadataTuple> {
        get_metadata(path, use_apparent_size, follow)
    }

    fn target_is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    #[cfg(target_family = "unix")]
    fn ino(&self) -> u64 {
        std::os::unix::fs::DirEntryExt::ino(self)
    }

    fn child_opener(&self) -> Opener {
        Opener::Std
    }
}

// An entry read from a directory fd. `share` is the directory's fd when its
// subdirectories may open relative to it.
#[cfg(target_os = "linux")]
struct FdEntry<'a> {
    dir: &'a Arc<dir_fd::DirFd>,
    share: bool,
    name: &'a std::ffi::CStr,
    raw: &'a dir_fd::RawEntry,
}

#[cfg(target_os = "linux")]
impl WalkEntry for FdEntry<'_> {
    fn path(&self, dir: &Path) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        dir.join(std::ffi::OsStr::from_bytes(self.name.to_bytes()))
    }

    fn kind(&self) -> Option<Kind> {
        let (dir, file, symlink) = match self.raw.d_type {
            libc::DT_DIR => (true, false, false),
            libc::DT_REG => (false, true, false),
            libc::DT_LNK => (false, false, true),
            // The filesystem doesn't fill in d_type: ask.
            libc::DT_UNKNOWN => {
                let st = dir_fd::stat_entry(self.dir, self.name, false).ok()?;
                (st.is_dir(), st.is_file(), st.is_symlink())
            }
            _ => (false, false, false),
        };
        Some(Kind { dir, file, symlink })
    }

    fn is_hidden(&self) -> bool {
        self.name.to_bytes().starts_with(b".")
    }

    fn metadata(
        &self,
        path: &Path,
        use_apparent_size: bool,
        follow: bool,
    ) -> Option<MetadataTuple> {
        let st = dir_fd::stat_entry(self.dir, self.name, follow).ok()?;
        crate::platform::tuple_from_fields(path, &st.fields(), use_apparent_size)
    }

    fn target_is_file(&self, _path: &Path) -> bool {
        dir_fd::stat_entry(self.dir, self.name, true).is_ok_and(|st| st.is_file())
    }

    fn ino(&self) -> u64 {
        self.raw.ino
    }

    fn child_opener(&self) -> Opener {
        Opener::Fd(if self.share {
            dir_fd::At::Parent(self.dir.clone(), self.name.to_owned())
        } else {
            dir_fd::At::Path
        })
    }
}

fn walk_dir<'scope>(
    scope: &rayon::Scope<'scope>,
    pending: Arc<PendingDir>,
    opener: Opener,
    walk_data: &'scope WalkData<'scope>,
) {
    match opener {
        Opener::Std => walk_dir_std(scope, pending, walk_data),
        #[cfg(target_os = "linux")]
        Opener::Fd(at) => walk_dir_fd(scope, pending, at, walk_data),
    }
}

// Under `-L` a followed link can lead back to a directory we are already
// inside. Don't list it again: like `du -L`, skip the loop silently. Its
// childless Node is dropped by `clean_inodes`, which has already seen the
// ancestor's inode.
fn is_loop(pending: &PendingDir, is_dir: bool, tuple: Option<MetadataTuple>) -> bool {
    pending.is_symlink && is_dir && is_ancestor(pending, tuple)
}

fn record_not_found(dir: &Path, walk_data: &WalkData) {
    let mut editable_error = walk_data.errors.lock().unwrap();
    let bad_file = dir.as_os_str().to_string_lossy().into();
    editable_error.file_not_found.insert(bad_file);
}

// Same outcomes as `walk_dir_std`, but the directory is opened once (relative
// to its parent's fd when that was kept) and its entries are read and stat'd
// through that fd. The directory's own stat is an `fstat` of it.
#[cfg(target_os = "linux")]
fn walk_dir_fd<'scope>(
    scope: &rayon::Scope<'scope>,
    pending: Arc<PendingDir>,
    at: dir_fd::At,
    walk_data: &'scope WalkData<'scope>,
) {
    use crate::platform::tuple_from_fields;
    use rayon::iter::IntoParallelRefIterator;
    let apparent = walk_data.use_apparent_size;
    let follow = pending.is_symlink;

    // `open_error`: the directory exists but couldn't be opened (no read
    // permission, ...), which `walk_dir_std` reports from `read_dir`.
    let (dir, is_dir_path, is_file_path, tuple, open_error) =
        match dir_fd::open_dir(&at, &pending.dir, follow) {
            Ok(dir) => {
                let tuple = dir_fd::fstat_dir(&dir)
                    .ok()
                    .and_then(|st| tuple_from_fields(&pending.dir, &st.fields(), apparent));
                (Some(dir), true, false, tuple, None)
            }
            // Not a directory, gone, or unreadable: stat it the way
            // `walk_dir_std` would have to tell which.
            Err(e) => match dir_fd::stat_at(&at, &pending.dir, follow) {
                Ok(st) => {
                    let tuple = tuple_from_fields(&pending.dir, &st.fields(), apparent);
                    let open_error = st.is_dir().then_some(e);
                    (None, st.is_dir(), st.is_file(), tuple, open_error)
                }
                Err(_) => (None, false, false, None, None),
            },
        };
    // Done with the parent's fd.
    drop(at);
    let _ = pending.cached_metadata.set(tuple);

    if is_loop(&pending, is_dir_path, tuple) {
        // Nothing to list.
    } else if let Some(dir) = dir {
        let (listing, error) =
            dir_fd::read_entries(&dir, |e| record_error(e, &pending.dir, walk_data));
        pending
            .children
            .lock()
            .unwrap()
            .reserve(listing.entries.len());

        // Keep this fd for the subdirectories to open from, unless the walk
        // already holds too many.
        let dir = Arc::new(dir);
        let share = dir_fd::may_share();
        let file_nodes: Vec<Node> = listing
            .entries
            .par_iter()
            .filter_map(|raw| {
                let entry = FdEntry {
                    dir: &dir,
                    share,
                    name: listing.name(raw),
                    raw,
                };
                process_entry(scope, &pending, &entry, walk_data)
            })
            .collect();

        if !file_nodes.is_empty() {
            pending.children.lock().unwrap().extend(file_nodes);
        }
        if let Some(failed) = error {
            record_error(&failed, &pending.dir, walk_data);
        }
    } else if let Some(failed) = open_error {
        record_error(&failed, &pending.dir, walk_data);
    } else if !is_dir_path && !is_file_path {
        record_not_found(&pending.dir, walk_data);
    }

    finalize_chain(pending, is_file_path, walk_data);
}

fn walk_dir_std<'scope>(
    scope: &rayon::Scope<'scope>,
    pending: Arc<PendingDir>,
    walk_data: &'scope WalkData<'scope>,
) {
    let md_result = if pending.is_symlink {
        fs::metadata(&pending.dir)
    } else {
        fs::symlink_metadata(&pending.dir)
    };
    let (is_dir_path, is_file_path, tuple) = match &md_result {
        Ok(m) => (
            m.is_dir(),
            m.is_file(),
            tuple_from_metadata(&pending.dir, m, walk_data.use_apparent_size),
        ),
        Err(_) => (false, false, None),
    };
    let _ = pending.cached_metadata.set(tuple);

    if is_loop(&pending, is_dir_path, tuple) {
        // Nothing to list.
    } else if is_dir_path {
        // EINTR is the only retryable error. Looping iteratively (rather than
        // recursing on retry, like the old code) keeps stack depth O(1).
        loop {
            let entries = match fs::read_dir(&pending.dir) {
                Ok(entries) => entries,
                Err(ref failed) => {
                    record_error(failed, &pending.dir, walk_data);
                    if is_retryable(failed) {
                        continue;
                    }
                    break;
                }
            };

            // Drain into a Vec before doing anything observable on `pending`.
            // This is the load-bearing structural choice for retry safety: if
            // we decide to retry, we throw the Vec away and re-list, with no
            // spawned subdir tasks or pushed file nodes to roll back.
            let collected: Vec<_> = entries.collect();

            // If any entry yielded a retryable error, throw the Vec away and
            // re-list. We record only that one error (which bumps the EINTR
            // counter and trips a panic threshold if retries are runaway);
            // other errors aren't recorded yet because they'll resurface on
            // retry if they're real, and recording them now would log
            // phantoms when the retry succeeds cleanly.
            if let Some(failed) = collected
                .iter()
                .filter_map(|r| r.as_ref().err())
                .find(|e| is_retryable(e))
            {
                record_error(failed, &pending.dir, walk_data);
                continue;
            }

            // Commit point: from here on we mutate `pending`. File nodes
            // are accumulated thread-locally by rayon's collect (no lock
            // contention in the hot loop) and merged with one extend.
            // Subdirs spawn from inside process_entry and bubble their own
            // Node in via finalize_chain later; those still take the lock,
            // but at most once per subdir.
            //
            // Pre-reserve children capacity to `collected.len()` (an upper
            // bound: every entry contributes at most one child Node, either
            // as a file via the extend below or as a subdir via bubble-up
            // in finalize_chain).
            {
                let mut children = pending.children.lock().unwrap();
                children.reserve(collected.len());
            }

            let file_nodes: Vec<Node> = collected
                .into_par_iter()
                .filter_map(|r| match r {
                    Ok(entry) => process_entry(scope, &pending, &entry, walk_data),
                    Err(failed) => {
                        record_error(&failed, &pending.dir, walk_data);
                        None
                    }
                })
                .collect();

            if !file_nodes.is_empty() {
                pending.children.lock().unwrap().extend(file_nodes);
            }
            break;
        }
    } else if !is_file_path {
        record_not_found(&pending.dir, walk_data);
    }

    // A file root, or a symlink to a file under `-L`, also comes through
    // here: build its Node as a file so `-f` counts it.
    finalize_chain(pending, is_file_path, walk_data);
}

// Returns the file's Node when the entry is a file (so the caller can
// gather it via rayon's collect). Returns None for ignored entries and
// for subdirectories. Subdirs spawn a walk task and contribute their
// Node later via finalize_chain instead.
fn process_entry<'scope>(
    scope: &rayon::Scope<'scope>,
    pending: &Arc<PendingDir>,
    entry: &impl WalkEntry,
    walk_data: &'scope WalkData<'scope>,
) -> Option<Node> {
    // Compute path + kind once per entry and thread them through.
    // `entry.path()` allocates a PathBuf; `entry.kind()` can require a
    // stat on filesystems without d_type support.
    let path = entry.path(&pending.dir);
    let kind = entry.kind()?;
    // Fetch metadata at most once per entry. Without filters, the
    // per-file stat lives inside `build_node` as before. With filters,
    // we used to stat twice — once in `ignore_file` for the filter
    // check, once in `build_node` to actually build the Node. Now we
    // fetch once and thread the tuple through.
    //
    // Use the user's `use_apparent_size` flag at fetch time so the
    // tuple is already in the form `build_node` wants. `ignore_file`
    // discards the size field, so this is harmless for the filter
    // logic but means the tuple can be reused unchanged below.
    let mut prefetched: Option<MetadataTuple> = None;
    // Fast path: no filters means `ignore_file` has nothing to do. On a
    // default walk this avoids a function call, a HashSet probe, and an
    // OsString allocation for `file_name` per entry. We still need to honour
    // `ignore_hidden` separately when no other filters are set.
    if walk_data.has_any_filter {
        if filter_needs_metadata(walk_data) {
            let follow_links = walk_data.follow_links && kind.symlink;
            prefetched = entry.metadata(&path, walk_data.use_apparent_size, follow_links);
        }
        if ignore_file(entry, &path, kind, prefetched.as_ref(), walk_data) {
            return None;
        }
    } else if walk_data.ignore_hidden && entry.is_hidden() {
        return None;
    }
    let is_symlink = kind.symlink;

    // If the entry is a directory we'll spawn off a new task to walk it.
    if kind.dir || (walk_data.follow_links && is_symlink) {
        // Increment must happen before scope.spawn so a fast child's decrement
        // can never observe pending = 0 before this walk_dir's finalize_chain
        // runs. It can be Relaxed ordering because rayon's scope spawn does
        // its own fencing.
        pending.pending.fetch_add(1, AtomicOrdering::Relaxed);

        let child = Arc::new(PendingDir {
            dir: path,
            depth: pending.depth + 1,
            is_symlink,
            parent: Some(pending.clone()),
            pending: AtomicUsize::new(1),
            children: Mutex::new(Vec::new()),
            cached_metadata: OnceLock::new(),
        });
        let opener = entry.child_opener();
        scope.spawn(move |s| walk_dir(s, child, opener, walk_data));
        return None;
    }

    // Under `-f` / `--filecount` without metadata-needing filters,
    // the file's `MetadataTuple` is mostly thrown away, so we create
    // a fake `MetadataTuple` to avoid the syscall.
    //
    // `node_from_tuple` sets size to 1 unconditionally and the time
    // fields are only consulted when `-M` / `-A` / `-y` are active.
    // The only field actually consumed downstream is `inode_device`
    // for `clean_inodes` dedup, and both halves are available
    // without a syscall:
    //
    //   * `inode` comes from `getdents64`'s `d_ino` (already returned
    //     from the listing that gave us this entry; surfaced via
    //     `WalkEntry::ino()` on unix). On Linux's getdents64, d_ino
    //     matches statx's stx_ino — confirmed by the kernel's filldir
    //     callback, which copies the inode straight from the dentry.
    //
    //   * `dev` is the parent directory's dev. Cross-mount transitions
    //     can only happen at directory boundaries, and each such
    //     boundary is a fresh `walk_dir` invocation that re-stats the
    //     mount point — so within a single dir's child list, every
    //     non-directory entry shares its dev with the parent.
    //
    // Synthesise the tuple instead of statting. Gated three ways:
    // (a) prefetched is None — no filter wanted metadata. This
    //     transitively guarantees no time filter (`-M` / `-A` / `-y`)
    //     is set, because `filter_needs_metadata()` returns true under
    //     any of those. With no time filter, the synthesised `times=0`
    //     are inert downstream: `is_filtered_out_due_to_file_time(&None,
    //     _)` short-circuits to false in `node_from_tuple`.
    // (b) `-f` is on — otherwise size/times do matter for display.
    // (c) `-L` is off — under follow_links, a symlink-to-file would
    //     have been dedup'd against its target via stat-follow; d_ino
    //     gives the symlink's own inode, a different key. Falling back
    //     to the stat path under `-L` preserves previous behavior.
    // Unix-gated: on Windows there's no cheap `d_ino`-equivalent in
    // `DirEntry`, so the existing stat path keeps running there.
    #[cfg(target_family = "unix")]
    if prefetched.is_none() && walk_data.by_filecount && !walk_data.follow_links {
        let parent_dev = pending
            .cached_metadata
            .get()
            .copied()
            .flatten()
            .and_then(|t| t.1.map(|(_, dev)| dev))
            .unwrap_or(0);
        prefetched = Some((0, Some((entry.ino(), parent_dev)), (0, 0, 0)));
    }

    let follow = walk_data.follow_links && is_symlink;
    let node = match prefetched {
        Some(data) => Some(data),
        None => entry.metadata(&path, walk_data.use_apparent_size, follow),
    }
    .and_then(|data| {
        build_node(
            path,
            vec![],
            Some(data),
            is_symlink,
            kind.file,
            pending.depth,
            walk_data,
        )
    });

    // Skip files a filter zeroed out: their blocks must stay unclaimed so a
    // clone that is shown gets charged for them.
    if let Some(shared) = &walk_data.shared_blocks
        && kind.file
        && let Some(n) = &node
        && n.size > 0
        && let Some(id) = n.inode_device
    {
        let blocks = get_shared_blocks(&n.name, id.1);
        if blocks != SharedBlocks::default() {
            shared.lock().unwrap().insert(id, blocks);
        }
    }

    let prog_data = &walk_data.progress_data;
    prog_data.num_files.fetch_add(1, ORDERING);
    if let Some(ref n) = node {
        prog_data.total_file_size.fetch_add(n.size, ORDERING);
    }
    node
}

// Iteratively bubbles completions up the parent chain, taking exactly one
// lock per directory along the way.
//
// Each iteration "completes" `pending`. We carry `node_to_push` between
// iterations: it holds the previous level's built Node so we can push it
// into `pending.children` in the same critical section as our own
// decrement. That collapses what would otherwise be three separate locks
// per directory (push from child, decrement, take children) into one.
//
// Termination paths:
//   1. pending stays > 0 after decrement: not the last completer. Return
//      with the prior level's Node already pushed into our children.
//   2. pending hits 0 and parent is None: this is the synthetic outer
//      created in `walk_it`. Its `children` now holds the finished root
//      Node; `walk_it` drains it after `rayon::scope` returns.
//
// `is_file` says whether the first `pending` is really a file (a file root, or
// a symlink to a file under `-L`). Every level above it is a directory.
fn finalize_chain(mut pending: Arc<PendingDir>, mut is_file: bool, walk_data: &WalkData) {
    let mut node_to_push: Option<Node> = None;
    loop {
        // Single critical section per directory: push the prior level's
        // Node, decrement (atomically, since `pending` is a separate
        // primitive from the children Vec), and (if we're the last
        // completer) take our children so we can build our own Node
        // outside the lock.
        //
        // The fetch_sub runs while holding the children mutex. That's not
        // required for the atomic itself, but it lets the "am I last?"
        // check and the subsequent `take` happen back-to-back without
        // re-locking, and it serializes against any concurrent push from
        // a sibling task that hasn't yet decremented.
        let (parent, children) = {
            let mut children_guard = pending.children.lock().unwrap();
            if let Some(n) = node_to_push.take() {
                children_guard.push(n);
            }
            // Relaxed: the children mutex carries the happens-before edge
            // an Acquire fence would otherwise provide.
            if pending.pending.fetch_sub(1, AtomicOrdering::Relaxed) != 1 {
                return;
            }
            let Some(parent) = pending.parent.clone() else {
                return;
            };
            (parent, std::mem::take(&mut *children_guard))
        };
        let cached = pending.cached_metadata.get().copied().flatten();
        node_to_push = build_node(
            pending.dir.clone(),
            children,
            cached,
            pending.is_symlink,
            is_file,
            pending.depth,
            walk_data,
        );
        is_file = false;
        pending = parent;
    }
}

fn is_retryable(failed: &Error) -> bool {
    failed.kind() == std::io::ErrorKind::Interrupted
}

fn record_error(failed: &Error, dir: &Path, walk_data: &WalkData) {
    let mut editable_error = walk_data.errors.lock().unwrap();
    match failed.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::InvalidInput => {
            editable_error
                .no_permissions
                .insert(dir.to_string_lossy().into());
        }
        std::io::ErrorKind::NotFound => {
            editable_error
                .file_not_found
                .insert(dir.to_string_lossy().into());
        }
        std::io::ErrorKind::Interrupted => {
            editable_error.interrupted_error += 1;
            // This does happen on some systems. It was set to 3 but sometimes dust runs would exceed this
            // However, if there is no limit this results in infinite retrys and dust never finishes
            if editable_error.interrupted_error > 999 {
                eprintln!(
                    "Too many Interrupted Errors occurred while scanning filesystem, skipping: {}",
                    dir.to_string_lossy()
                );
            }
        }
        _ => {
            editable_error.unknown_error.insert(failed.to_string());
        }
    }
}

mod tests {

    #[allow(unused_imports)]
    use super::*;

    #[cfg(test)]
    fn create_node() -> Node {
        Node {
            name: PathBuf::new(),
            size: 10,
            children: vec![],
            inode_device: Some((5, 6)),
            depth: 0,
        }
    }

    #[cfg(test)]
    fn create_walker<'a>(use_apparent_size: bool) -> WalkData<'a> {
        use crate::PIndicator;
        let indicator = PIndicator::build_me();
        WalkData {
            ignore_directories: HashSet::new(),
            filter_regex: &[],
            invert_filter_regex: &[],
            allowed_filesystems: HashSet::new(),
            filter_modified_time: Some((Operator::GreaterThan, 0)),
            filter_accessed_time: Some((Operator::GreaterThan, 0)),
            filter_changed_time: Some((Operator::GreaterThan, 0)),
            use_apparent_size,
            by_filecount: false,
            by_filetime: &None,
            ignore_hidden: false,
            follow_links: false,
            progress_data: indicator.data.clone(),
            errors: Arc::new(Mutex::new(RuntimeErrors::default())),
            has_any_filter: true,
            shared_blocks: None,
        }
    }

    #[test]
    #[allow(clippy::redundant_clone)]
    fn test_should_ignore_file() {
        let mut inodes = FxHashSet::default();
        let mut counted = CountedShared::default();
        let shared = SharedMap::default();
        let n = create_node();
        let walkdata = create_walker(false);

        // First time we insert the node
        assert_eq!(
            clean_inodes(n.clone(), &mut inodes, &mut counted, &shared, &walkdata),
            Some(n.clone())
        );

        // Second time is a duplicate - we ignore it
        assert_eq!(
            clean_inodes(n.clone(), &mut inodes, &mut counted, &shared, &walkdata),
            None
        );
    }

    #[test]
    #[allow(clippy::redundant_clone)]
    fn test_should_ignore_duplicate_inodes_with_apparent_size() {
        let mut inodes = FxHashSet::default();
        let mut counted = CountedShared::default();
        let shared = SharedMap::default();
        let n = create_node();
        let walkdata = create_walker(true);

        // Like `du -b`, apparent size counts each inode (hard link) once.
        assert_eq!(
            clean_inodes(n.clone(), &mut inodes, &mut counted, &shared, &walkdata),
            Some(n.clone())
        );
        assert_eq!(
            clean_inodes(n.clone(), &mut inodes, &mut counted, &shared, &walkdata),
            None
        );
    }

    #[cfg(not(shared_extents))]
    #[test]
    fn test_full_clones_counted_once() {
        let file = |name: &str, ino| Node {
            name: PathBuf::from(name),
            size: 4096,
            children: vec![],
            inode_device: Some((ino, 1)),
            depth: 1,
        };
        let dir = Node {
            name: PathBuf::from("dir"),
            size: 0,
            children: vec![
                file("original", 1),
                file("clone", 2),
                // Not a full clone of anything: no clone id recorded.
                file("other", 3),
            ],
            inode_device: Some((10, 1)),
            depth: 0,
        };
        let shared =
            SharedMap::from_iter([((1, 1), NonZeroU64::new(1)), ((2, 1), NonZeroU64::new(1))]);

        let walkdata = create_walker(false);
        let cleaned = clean_inodes(
            dir,
            &mut FxHashSet::default(),
            &mut CountedShared::default(),
            &shared,
            &walkdata,
        )
        .unwrap();

        let sizes: Vec<u64> = cleaned.children.iter().map(|c| c.size).collect();
        assert_eq!(sizes, vec![4096, 0, 4096]);
        assert_eq!(cleaned.size, 4096 * 2);
    }

    #[cfg(shared_extents)]
    #[test]
    fn test_count_range() {
        let mut ranges = BTreeMap::new();
        assert_eq!(count_range(&mut ranges, 100, 200), 0);
        // Same range again: all of it was counted.
        assert_eq!(count_range(&mut ranges, 100, 200), 100);
        // Split differently from the first: still all counted.
        assert_eq!(count_range(&mut ranges, 100, 140), 40);
        assert_eq!(count_range(&mut ranges, 140, 200), 60);
        // Partial overlap at either end.
        assert_eq!(count_range(&mut ranges, 50, 120), 20);
        assert_eq!(count_range(&mut ranges, 180, 260), 20);
        // Disjoint, then a range spanning it and the gap before it.
        assert_eq!(count_range(&mut ranges, 300, 400), 0);
        assert_eq!(count_range(&mut ranges, 0, 500), 310);
        // Everything collapsed into one range.
        assert_eq!(ranges, BTreeMap::from([(0, 500)]));
    }

    #[cfg(shared_extents)]
    #[test]
    fn test_shared_extents_counted_once() {
        let file = |name: &str, ino| Node {
            name: PathBuf::from(name),
            size: 4096 * 4,
            children: vec![],
            inode_device: Some((ino, 1)),
            depth: 1,
        };
        let dir = Node {
            name: PathBuf::from("dir"),
            size: 0,
            children: vec![file("original", 1), file("clone", 2), file("partial", 3)],
            inode_device: Some((10, 1)),
            depth: 0,
        };
        let shared = SharedMap::from_iter([
            ((1, 1), [(0, 4096 * 4)].into()),
            // Full clone of original, mapped as two extents.
            ((2, 1), [(0, 4096 * 2), (4096 * 2, 4096 * 4)].into()),
            // Clone with its last block rewritten elsewhere on disk.
            ((3, 1), [(0, 4096 * 3), (4096 * 100, 4096 * 101)].into()),
        ]);

        let walkdata = create_walker(false);
        let cleaned = clean_inodes(
            dir,
            &mut FxHashSet::default(),
            &mut CountedShared::default(),
            &shared,
            &walkdata,
        )
        .unwrap();

        let sizes: Vec<u64> = cleaned.children.iter().map(|c| c.size).collect();
        assert_eq!(sizes, vec![4096 * 4, 0, 4096]);
        assert_eq!(cleaned.size, 4096 * 5);
    }

    #[test]
    fn test_total_ordering_of_sort_by_inode() {
        use std::str::FromStr;

        let a = Node {
            name: PathBuf::from_str("a").unwrap(),
            size: 0,
            children: vec![],
            inode_device: Some((3, 66310)),
            depth: 0,
        };

        let b = Node {
            name: PathBuf::from_str("b").unwrap(),
            size: 0,
            children: vec![],
            inode_device: None,
            depth: 0,
        };

        let c = Node {
            name: PathBuf::from_str("c").unwrap(),
            size: 0,
            children: vec![],
            inode_device: Some((1, 66310)),
            depth: 0,
        };

        assert_eq!(sort_by_inode(&a, &b), Ordering::Greater);
        assert_eq!(sort_by_inode(&a, &c), Ordering::Greater);
        assert_eq!(sort_by_inode(&c, &b), Ordering::Greater);

        assert_eq!(sort_by_inode(&b, &a), Ordering::Less);
        assert_eq!(sort_by_inode(&c, &a), Ordering::Less);
        assert_eq!(sort_by_inode(&b, &c), Ordering::Less);
    }

    #[cfg(test)]
    fn count_nodes(node: &Node) -> usize {
        let mut count = 0;
        let mut stack: Vec<&Node> = vec![node];
        while let Some(n) = stack.pop() {
            count += 1;
            stack.extend(n.children.iter());
        }
        count
    }

    #[cfg(test)]
    fn max_depth(node: &Node) -> usize {
        let mut max = node.depth;
        let mut stack: Vec<&Node> = vec![node];
        while let Some(n) = stack.pop() {
            if n.depth > max {
                max = n.depth;
            }
            stack.extend(n.children.iter());
        }
        max
    }

    // Mac cannot handle long files names, with DEPTH levels the path becomes too long
    #[cfg_attr(target_os = "macos", ignore)]
    #[test]
    fn test_walk_deeply_nested_tree() {
        // Builds tmp/a/a/.../a (DEPTH levels) and walks it. Catches regressions
        // back to a recursive walker, which would risk stack overflow on deep
        // trees (the original motivation for the removed -S flag).
        const DEPTH: usize = 500;
        let tmp = tempfile::tempdir().unwrap();
        let mut path = tmp.path().to_path_buf();
        for _ in 0..DEPTH {
            path.push("a");
            std::fs::create_dir(&path).unwrap();
        }

        let walkdata = create_walker(true);
        let mut roots = HashSet::new();
        roots.insert(tmp.path().to_path_buf());

        let result = walk_it(roots, &walkdata);
        assert_eq!(result.len(), 1);
        assert_eq!(max_depth(&result[0]), DEPTH);
        // Root + DEPTH descendants, each holding exactly one child.
        assert_eq!(count_nodes(&result[0]), DEPTH + 1);
    }

    #[test]
    fn test_walk_wide_directory() {
        // Many sibling files in one directory exercise the per-directory
        // parallel iteration: every file pushes into the same parent's
        // `children` Mutex, and finalize_chain is the sole reader.
        use std::io::Write;
        const N: usize = 500;
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..N {
            let mut f = std::fs::File::create(tmp.path().join(format!("f{i}"))).unwrap();
            writeln!(f, "{i}").unwrap();
        }

        let walkdata = create_walker(true);
        let mut roots = HashSet::new();
        roots.insert(tmp.path().to_path_buf());

        let result = walk_it(roots, &walkdata);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].children.len(), N);
        assert_eq!(count_nodes(&result[0]), N + 1);
    }

    #[test]
    fn test_walk_missing_root_records_file_not_found() {
        // A root that is neither a dir nor a file hits the `else if
        // !pending.dir.is_file()` branch in walk_dir and should be recorded
        // under `file_not_found`.
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");

        let walkdata = create_walker(true);
        let mut roots = HashSet::new();
        roots.insert(missing.clone());

        let _ = walk_it(roots, &walkdata);
        let errors = walkdata.errors.lock().unwrap();
        assert!(
            errors
                .file_not_found
                .contains(&missing.to_string_lossy().into_owned()),
            "expected file_not_found to contain {missing:?}, got {:?}",
            errors.file_not_found
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_walk_permission_denied_subdir_is_recorded() {
        // A subdirectory we can't read should land in `no_permissions` via
        // record_error's PermissionDenied arm. Skipped when running as root,
        // since chmod 000 doesn't deny root.
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let locked = tmp.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Probe: if we can still list it, we're effectively root (or the FS
        // ignores mode bits) and the test can't observe a PermissionDenied.
        if std::fs::read_dir(&locked).is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let walkdata = create_walker(true);
        let mut roots = HashSet::new();
        roots.insert(tmp.path().to_path_buf());

        let _ = walk_it(roots, &walkdata);

        // Restore permissions before tempdir's Drop tries to clean up.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        let errors = walkdata.errors.lock().unwrap();
        assert!(
            errors
                .no_permissions
                .contains(&locked.to_string_lossy().into_owned()),
            "expected no_permissions to contain {locked:?}, got {:?}",
            errors.no_permissions
        );
    }

    #[test]
    fn test_record_error_not_found_records_path() {
        // A NotFound from read_dir (the dir vanished after its stat) must
        // record the path, not the error text.
        let walkdata = create_walker(true);
        let dir = PathBuf::from("gone/dir");
        let err = Error::from(std::io::ErrorKind::NotFound);
        record_error(&err, &dir, &walkdata);
        let errors = walkdata.errors.lock().unwrap();
        assert!(
            errors.file_not_found.contains("gone/dir"),
            "got {:?}",
            errors.file_not_found
        );
        assert_eq!(errors.file_not_found.len(), 1);
    }

    // A tree with every kind of entry the walkers treat differently: files,
    // hard links, links to files and directories, a broken link, a link
    // loop, hidden and non-UTF-8 names, an empty directory, and directories
    // we can't read (no permissions at all, or read but no search) partway
    // down.
    // Gives the locked directories their permissions back on drop, even if
    // the test panics, so the temp dir can be removed.
    #[cfg(all(test, target_os = "linux"))]
    struct Unlock(Vec<PathBuf>);

    #[cfg(all(test, target_os = "linux"))]
    impl Drop for Unlock {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for dir in &self.0 {
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
            }
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    fn build_mixed_tree(root: &Path) -> Unlock {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{PermissionsExt, symlink};

        let mk = |p: &Path| std::fs::create_dir_all(p).unwrap();
        let a = root.join("a");
        let deep = a.join("b/c/d");
        mk(&deep);
        std::fs::write(a.join("one"), vec![1u8; 5000]).unwrap();
        std::fs::write(deep.join("two"), vec![2u8; 70_000]).unwrap();
        std::fs::hard_link(a.join("one"), deep.join("one-again")).unwrap();
        std::fs::write(a.join(".hidden"), "h").unwrap();
        let odd = root.join(OsStr::from_bytes(b"dir-\xff\xfe"));
        mk(&odd);
        std::fs::write(odd.join(OsStr::from_bytes(b"f\x80le")), vec![3u8; 9000]).unwrap();
        mk(&root.join("empty"));
        symlink("one", a.join("link-to-file")).unwrap();
        symlink("b", a.join("link-to-dir")).unwrap();
        symlink("nowhere", a.join("broken")).unwrap();
        symlink("..", deep.join("loop")).unwrap();

        let locked = a.join("b/locked");
        mk(&locked.join("inner"));
        std::fs::write(locked.join("inner/f"), "x").unwrap();
        let no_search = a.join("b/no-search");
        mk(&no_search.join("sub"));
        std::fs::write(no_search.join("f"), "y").unwrap();
        let unlock = Unlock(vec![locked.clone(), no_search.clone()]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&no_search, std::fs::Permissions::from_mode(0o644)).unwrap();
        unlock
    }

    #[cfg(all(test, target_os = "linux"))]
    fn same_tree(a: &Node, b: &Node) -> bool {
        a.name == b.name
            && a.size == b.size
            && a.inode_device == b.inode_device
            && a.depth == b.depth
            && a.children.len() == b.children.len()
            && a.children
                .iter()
                .zip(&b.children)
                .all(|(x, y)| same_tree(x, y))
    }

    // The fd walker must give the same tree and the same errors as the
    // `std::fs` one it replaces on Linux, under each flag that changes what
    // gets stat'd or how.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_fd_walker_matches_std_walker() {
        let tmp = tempfile::tempdir().unwrap();
        let locked = build_mixed_tree(tmp.path());
        // Root (or a filesystem ignoring modes) can read the locked dirs.
        let modes_apply = std::fs::read_dir(&locked.0[0]).is_err();

        type Setup = fn(&mut WalkData);
        let setups: [(&str, Setup); 7] = [
            ("time filters", |_| {}),
            ("no filters", |w| {
                w.filter_modified_time = None;
                w.filter_accessed_time = None;
                w.filter_changed_time = None;
                w.has_any_filter = false;
            }),
            ("disk usage", |w| w.use_apparent_size = false),
            ("filecount", |w| {
                w.filter_modified_time = None;
                w.filter_accessed_time = None;
                w.filter_changed_time = None;
                w.has_any_filter = false;
                w.by_filecount = true;
            }),
            ("follow links", |w| w.follow_links = true),
            ("hidden", |w| w.ignore_hidden = true),
            ("one filesystem", |w| {
                let dev = std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(".").unwrap());
                w.allowed_filesystems.insert(dev);
            }),
        ];
        for (label, setup) in setups {
            let mut results = Vec::new();
            for opener in [(|| Opener::Std) as fn() -> Opener, root_opener] {
                let mut walkdata = create_walker(true);
                setup(&mut walkdata);
                let mut roots = HashSet::new();
                roots.insert(tmp.path().to_path_buf());
                let nodes = walk_roots(roots, &walkdata, opener);
                let errors = walkdata.errors.lock().unwrap();
                let errors = (
                    errors.no_permissions.clone(),
                    errors.file_not_found.clone(),
                    errors.unknown_error.clone(),
                );
                results.push((nodes, errors));
            }
            let (std_nodes, std_errors) = &results[0];
            let (fd_nodes, fd_errors) = &results[1];
            assert_eq!(std_nodes.len(), 1, "{label}");
            assert_eq!(fd_nodes.len(), 1, "{label}");
            assert!(
                same_tree(&std_nodes[0], &fd_nodes[0]),
                "{label}: std {:#?}\nfd {:#?}",
                std_nodes[0],
                fd_nodes[0]
            );
            assert_eq!(std_errors, fd_errors, "{label}");
            // "locked" is reported as unreadable, and what's inside
            // "no-search" as not found.
            if modes_apply {
                assert!(!fd_errors.0.is_empty(), "{label}: {fd_errors:?}");
                assert!(!fd_errors.1.is_empty(), "{label}: {fd_errors:?}");
            }
        }

        drop(locked);
    }

    // A file root, a missing root and a symlink root go through the fd
    // walker's fallback stat rather than its open.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_fd_walker_matches_std_walker_on_odd_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("file");
        std::fs::write(&file, vec![0u8; 3000]).unwrap();
        let dir = tmp.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("f"), "x").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        let file_link = tmp.path().join("file-link");
        std::os::unix::fs::symlink(&file, &file_link).unwrap();
        let missing = tmp.path().join("missing");

        for root in [file, link, file_link, missing] {
            let mut results = Vec::new();
            for opener in [(|| Opener::Std) as fn() -> Opener, root_opener] {
                let walkdata = create_walker(true);
                let roots = HashSet::from([root.clone()]);
                let nodes = walk_roots(roots, &walkdata, opener);
                let not_found = walkdata.errors.lock().unwrap().file_not_found.clone();
                results.push((nodes, not_found));
            }
            assert_eq!(results[0].0.len(), results[1].0.len(), "{root:?}");
            for (a, b) in results[0].0.iter().zip(&results[1].0) {
                assert!(same_tree(a, b), "{root:?}: {a:#?} vs {b:#?}");
            }
            assert_eq!(results[0].1, results[1].1, "{root:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_ignore_hidden_non_utf8_name() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(OsStr::from_bytes(b".\xff")), "x").unwrap();
        std::fs::write(tmp.path().join("visible"), "y").unwrap();

        for has_any_filter in [false, true] {
            let mut walkdata = create_walker(true);
            walkdata.ignore_hidden = true;
            walkdata.has_any_filter = has_any_filter;
            walkdata.filter_modified_time = None;
            walkdata.filter_accessed_time = None;
            walkdata.filter_changed_time = None;
            let mut roots = HashSet::new();
            roots.insert(tmp.path().to_path_buf());
            let result = walk_it(roots, &walkdata);
            let names: Vec<_> = result[0].children.iter().map(|c| c.name.clone()).collect();
            assert_eq!(
                names,
                vec![tmp.path().join("visible")],
                "filter={has_any_filter}"
            );
        }
    }
}
