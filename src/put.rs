//! `rip FILE...`: operand splitting, refusals, trash placement (`choose`,
//! `choose_topdir`, `topdir_trash`), the rename path and the cross-filesystem
//! copy fallback. See docs/design.md §3 (placement for put) and §5 (crash
//! consistency).

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use jiff::civil;
use rustix::fs::{CWD, Mode, mkdirat};
use rustix::io::Errno;

use crate::info::{self, Scope};
use crate::mounts::{self, FsId, Mount, Mounts};
use crate::sys::{self, Check, Dev, Ident, Lock, Meta, Policy, Removal, Remove};
use crate::trash::{self, Trash};
use crate::{Cx, Fallback, confirm, escape, human};

// ---------------------------------------------------------------------------
// Placement (docs/design.md §3.1, pure)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum Choice {
    Home,
    Topdir,
    Fallback(&'static str),
}

/// `Dev` is statx `st_dev` (one per btrfs subvolume). `FsId` is mountinfo
/// major:minor (one per filesystem). This is the only rule of the candidates
/// considered during design that never creates `.Trash-$uid` on the home
/// trash's own filesystem (docs/design.md §3.1).
pub fn choose(src_dev: Dev, src_fs: FsId, home_dev: Dev, home_fs: FsId) -> Choice {
    if src_dev == home_dev {
        Choice::Home
    } else if src_fs == home_fs {
        Choice::Fallback("it is on another subvolume of the home trash's filesystem")
    } else {
        Choice::Topdir
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Entry {
    Missing,
    Dir {
        uid: u32,
        sticky: bool,
    },
    /// A symlink, a plain file, a FIFO, ...
    Other,
}

/// Which spec method `choose_topdir` picked: `Admin` is `$topdir/.Trash/$uid`
/// (method 1), `User` is `$topdir/.Trash-$uid` (method 2). Either is used
/// as is when it is already the user's directory and created when missing.
#[derive(Clone, Copy, Debug)]
pub enum Pick {
    Admin,
    User,
}

/// Spec methods 1 and 2. `admin_uid` is only meaningful when `admin` is a
/// sticky directory.
pub fn choose_topdir(
    admin: Entry,
    admin_uid: Entry,
    user: Entry,
    uid: u32,
) -> Result<Pick, &'static str> {
    if matches!(admin, Entry::Dir { sticky: true, .. }) {
        match admin_uid {
            Entry::Dir { uid: u, .. } if u == uid => return Ok(Pick::Admin),
            Entry::Missing => return Ok(Pick::Admin),
            _ => {} // invalid: fall through to method 2
        }
    }
    match user {
        Entry::Dir { uid: u, .. } if u == uid => Ok(Pick::User),
        Entry::Missing => Ok(Pick::User),
        Entry::Dir { .. } => Err("its .Trash-UID belongs to another user"),
        Entry::Other => Err("its .Trash-UID is not a directory"),
    }
}

/// `dir/name`, opened as a real directory (`O_NOFOLLOW`: never follows a
/// symlink there), or why it is not usable as one: `Missing` (`ENOENT`, or
/// any other unexpected error -- matching the pre-fix `lstat`-based check's
/// "anything unexpected means not usable here" default) or `Other`
/// (something exists but is not a directory rip can use; `O_NOFOLLOW` turns
/// a symlink there into `ELOOP`, the fd-relative equivalent of a bare
/// `lstat` reporting it as not-a-directory).
enum Found {
    Missing,
    Dir(OwnedFd, Meta),
    Other,
}

fn find_dir(dir: impl AsFd, name: &OsStr) -> Found {
    match sys::open_dir(dir, name) {
        Ok(fd) => match sys::stat_at(&fd, ".") {
            Ok(m) => Found::Dir(fd, m),
            Err(_) => Found::Missing,
        },
        Err(e) if matches!(Errno::from_io_error(&e), Some(Errno::NOTDIR | Errno::LOOP)) => {
            Found::Other
        }
        Err(_) => Found::Missing,
    }
}

impl Found {
    fn entry(&self) -> Entry {
        match self {
            Found::Missing => Entry::Missing,
            Found::Dir(_, m) => Entry::Dir {
                uid: m.uid,
                sticky: m.sticky(),
            },
            Found::Other => Entry::Other,
        }
    }

    /// The directory itself when it was found; otherwise
    /// `mkdir_and_open(dir, name)`, which refuses (never follows) whatever
    /// else is there.
    fn open_or_mkdir(self, dir: impl AsFd, name: &OsStr) -> io::Result<OwnedFd> {
        match self {
            Found::Dir(fd, _) => Ok(fd),
            Found::Missing | Found::Other => mkdir_and_open(dir, name),
        }
    }
}

/// `mkdirat(dir, name, 0700)` (`EEXIST` ignored), then `open_dir` with
/// `O_NOFOLLOW`: fd-relative throughout, so an entry a concurrent writer
/// swaps for a symlink between the two calls is refused by `O_NOFOLLOW` on
/// the reopen, never followed (docs/design.md §3.1).
fn mkdir_and_open(dir: impl AsFd, name: &OsStr) -> io::Result<OwnedFd> {
    match mkdirat(&dir, name, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    sys::open_dir(dir, name)
}

/// A `topdir_trash` failure. `Refuse` is a hard failure for the whole
/// operand (docs/design.md §1: it is already inside the trash that would
/// be used or repaired) -- unlike every other reason here, it must never be
/// treated as "this topdir trash is unusable, fall back to copying
/// elsewhere instead".
pub enum TopdirErr {
    Refuse(String),
    Unusable(String),
}

impl From<String> for TopdirErr {
    fn from(s: String) -> Self {
        TopdirErr::Unusable(s)
    }
}

impl From<&str> for TopdirErr {
    fn from(s: &str) -> Self {
        TopdirErr::Unusable(s.to_string())
    }
}

/// Opens or creates the topdir trash for `src` (already known, by `choose`,
/// to need one), reached through mount `own`. Nothing is created until the
/// mount-id and subvolume checks below pass (docs/design.md §3.1).
/// `path` is the operand's own resolved path: `put_in` only
/// refuses a path inside a trash discovery could actually open, so this
/// checks it again here, against whichever directory is about to be used or
/// repaired -- catching a trash discovery skipped with a warning (e.g. its
/// `info/` is missing), which would otherwise get its missing half silently
/// recreated and reused to re-trash an entry already inside it (docs/design.md
/// §1).
///
/// Every lookup and creation below is relative to `top` (a verified fd on
/// the right mount and subvolume) or to a further fd opened with
/// `O_NOFOLLOW` under it -- never a fresh multi-component path walk from
/// `own.point`. `admin_path`/`admin_uid_path`/`user_path`/`trash_path` are
/// kept only for messages and for the returned `Trash`'s own `path` field;
/// nothing re-opens through them. That way a symlink a concurrent writer
/// swaps in for `.Trash`, `.Trash-$uid`, the uid subdir, `files/` or `info/`
/// after this function has already looked at it is refused by `O_NOFOLLOW`,
/// never followed (docs/design.md §3.1).
pub fn topdir_trash(own: &Mount, src: &Meta, uid: u32, path: &Path) -> Result<Trash, TopdirErr> {
    let top = sys::open_path(CWD, &own.point).map_err(|e| e.to_string())?;
    let top_id = sys::ident(&top).map_err(|e| e.to_string())?;
    if top_id.mnt != own.id {
        return Err("its mount point is covered by another mount".into());
    }
    if top_id.dev != src.id.dev {
        return Err("its mount root is on another subvolume".into());
    }

    let admin_path = own.point.join(".Trash");
    let uid_s = uid.to_string();
    let admin_uid_path = admin_path.join(&uid_s);
    let user_name = format!(".Trash-{uid}");
    let user_path = own.point.join(&user_name);

    let admin = find_dir(&top, OsStr::new(".Trash"));
    // Method 1 looks inside `.Trash` only when it is a sticky directory.
    let admin_uid = match &admin {
        Found::Dir(fd, m) if m.sticky() => find_dir(fd, OsStr::new(&uid_s)),
        _ => Found::Missing,
    };
    let user = find_dir(&top, OsStr::new(&user_name));

    if matches!(
        admin.entry(),
        Entry::Dir { sticky: false, .. } | Entry::Other
    ) {
        eprintln!(
            "rip: {} is not a sticky directory; not using it",
            admin_path.display()
        );
    }

    let pick = choose_topdir(admin.entry(), admin_uid.entry(), user.entry(), uid)?;
    let admin_trash = match (pick, &admin) {
        (Pick::Admin, Found::Dir(admin_fd, _)) => {
            match admin_uid.open_or_mkdir(admin_fd, OsStr::new(&uid_s)) {
                Ok(fd) => Some(fd),
                // Method 1's mkdirat(.Trash, uid) can still fail even though
                // .Trash itself passed the sticky check above (e.g. a quota
                // or an ACL); fall back to method 2 rather than failing the
                // whole operand.
                Err(e) => {
                    eprintln!(
                        "rip: cannot create {}: {e}; using {}",
                        admin_uid_path.display(),
                        user_path.display()
                    );
                    choose_topdir(Entry::Missing, Entry::Missing, user.entry(), uid)?;
                    None
                }
            }
        }
        _ => None,
    };
    let (trash_fd, trash_path) = match admin_trash {
        Some(fd) => (fd, admin_uid_path),
        None => {
            let fd = user
                .open_or_mkdir(&top, OsStr::new(&user_name))
                .map_err(|e| format!("cannot create {}: {e}", user_path.display()))?;
            (fd, user_path)
        }
    };

    if path.starts_with(&trash_path) {
        return Err(TopdirErr::Refuse(format!(
            "it is inside the trash at {}; use `rip purge` to delete it",
            trash_path.display()
        )));
    }

    let files_fd = mkdir_and_open(&trash_fd, OsStr::new("files"))
        .map_err(|e| format!("{}/files: {e}", trash_path.display()))?;
    let info_fd = mkdir_and_open(&trash_fd, OsStr::new("info"))
        .map_err(|e| format!("{}/info: {e}", trash_path.display()))?;

    let id = sys::ident(&trash_fd).map_err(|e| e.to_string())?;
    let files_id = sys::ident(&files_fd).map_err(|e| e.to_string())?;
    let info_id = sys::ident(&info_fd).map_err(|e| e.to_string())?;

    // Step 4: the trash dir, its files/ and info/ must all still share
    // `own`'s mount and the source's subvolume -- a race since step 1 is
    // caught here, on what was actually opened, never trusted from a path
    // (docs/design.md invariant 5).
    if id.mnt != own.id
        || id.dev != src.id.dev
        || files_id.mnt != own.id
        || files_id.dev != src.id.dev
        || info_id.mnt != own.id
        || info_id.dev != src.id.dev
    {
        return Err(format!(
            "{}: its trash directory is on another mount",
            trash_path.display()
        )
        .into());
    }

    Ok(Trash {
        scope: Scope::Topdir,
        path: trash_path,
        base: own.point.clone(),
        dir: trash_fd,
        files: files_fd,
        info: info_fd,
        id,
        files_id,
    })
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// One `rip FILE...` invocation: the home trash (always `trashes[0]`) plus
/// every topdir trash on a filesystem in `searched` or created by an operand,
/// one `DeletionDate` shared by the whole batch, and the home trash's own
/// placement identity (`choose()`'s `home_dev`/`home_fs`).
struct Session {
    trashes: Vec<Trash>,
    searched: Vec<FsId>,
    home_dev: Dev,
    home_fs: FsId,
    /// The home trash's `files/`, as a path (used to route a rename through
    /// a shared mount alongside the source's own path).
    home_files: PathBuf,
    date: civil::DateTime,
    /// The last operand's.
    parent: Option<Parent>,
}

/// The directory an operand is in, kept open for the next operand: those of
/// one command mostly share it.
struct Parent {
    /// As the operand names it.
    arg: PathBuf,
    fd: OwnedFd,
    id: Ident,
    /// Its canonical path in this namespace.
    path: PathBuf,
    /// The trash dir that it is or lies inside, by `(dev, ino)`.
    trash: Option<PathBuf>,
    /// It and the home trash's `files/` through one mount, once a rename
    /// needed them.
    route: Option<(OwnedFd, OwnedFd)>,
    /// The trash of its topdir, an index into `Session::trashes`, once an
    /// operand went there.
    topdir: Option<usize>,
}

impl Parent {
    /// Whether `path` leads to it now.
    fn is_at(&self, path: &Path) -> bool {
        sys::stat(path).is_ok_and(|m| m.id == self.id)
    }

    /// Whether `Session::open_parent` would find the same directory in the
    /// same place for `arg`: `arg` may lead through a symlink.
    fn is_current(&self, arg: &Path) -> bool {
        self.arg == arg
            && self.is_at(arg)
            && sys::fd_path(&self.fd).is_ok_and(|p| p == self.path)
            && self.is_at(&self.path)
    }
}

impl Session {
    fn new(cx: &Cx) -> Result<Self, String> {
        let home_path = trash::home_path()?;
        let home = trash::open_home(&home_path, true, cx.uid)
            .map_err(|e| format!("{}: {e}", home_path.display()))?
            .ok_or_else(|| format!("{}: could not open the home trash", home_path.display()))?;
        let home_dev = home.files_id.dev;
        let home_fs = cx
            .mounts
            .by_id(home.files_id.mnt)
            .map(|m| m.fs)
            .ok_or_else(|| {
                format!(
                    "{}: its files/ mount is not in /proc/self/mountinfo",
                    home.path.display()
                )
            })?;
        let home_files = home.path.join("files");

        Ok(Session {
            trashes: vec![home],
            searched: Vec::new(),
            home_dev,
            home_fs,
            home_files,
            date: sys::now().datetime(),
            parent: None,
        })
    }

    fn home(&self) -> &Trash {
        &self.trashes[0]
    }

    /// Finds the topdir trashes on filesystem `fs`, once.
    fn search(&mut self, cx: &Cx, fs: FsId) {
        if self.searched.contains(&fs) {
            return;
        }
        self.searched.push(fs);
        let mut warn = Vec::new();
        let ms = cx.mounts.iter().filter(|m| m.fs == fs);
        trash::discover(&mut self.trashes, ms, cx.uid, &mut warn);
        for w in &warn {
            eprintln!("rip: {w}");
        }
    }

    /// Adds a newly created topdir trash, so a later operand's refusal
    /// checks (`trash_at`/`contains_trash`) see it too. Returns its index.
    fn add(&mut self, t: Trash) -> usize {
        self.trashes.push(t);
        self.trashes.len() - 1
    }

    /// The path of the trash dir that is the directory `id`, if one is.
    fn trash_at(&self, id: Ident) -> Option<&Path> {
        let t = self.trashes.iter().find(|t| t.id.same_file(&id))?;
        Some(&t.path)
    }

    fn open_parent(&mut self, cx: &Cx, arg: PathBuf) -> Result<Parent, PutErr> {
        let fd = sys::open_path(CWD, &arg)?; // O_PATH|O_DIRECTORY: follows symlinks in the parent, as rm does
        let mut p = Parent {
            arg,
            id: sys::ident(&fd)?,
            path: sys::fd_path(&fd)?,
            fd,
            trash: None,
            route: None,
            topdir: None,
        };
        if !p.is_at(&p.path) {
            return Err("its parent directory moved while trashing".into());
        }
        // Not only its own: that may be mounted inside a trash.
        for m in cx.mounts.iter().filter(|m| p.path.starts_with(&m.point)) {
            self.search(cx, m.fs);
        }
        p.trash = p
            .path
            .ancestors()
            .find_map(|a| self.trash_at(sys::stat(a).ok()?.id))
            .map(Path::to_path_buf);
        Ok(p)
    }

    /// A trash dir found under `path`, comparing filesystem-internal paths
    /// (via `own`'s `FsId`) as well as the plain namespace view, so a trash
    /// reached through an alias mount (e.g. `/persist` vs `/mnt/root`) is
    /// still caught (docs/design.md §1).
    fn contains_trash<'a>(&'a self, ms: &Mounts, own: &Mount, path: &Path) -> Option<&'a Path> {
        let own_inside = mounts::inside(own, path);
        self.trashes
            .iter()
            .find(|t| {
                t.path.starts_with(path)
                    || own_inside.as_deref().is_some_and(|p| {
                        ms.by_id(t.id.mnt).is_some_and(|tm| {
                            tm.fs == own.fs
                                && mounts::inside(tm, &t.path).is_some_and(|tp| tp.starts_with(p))
                        })
                    })
            })
            .map(|t| t.path.as_path())
    }
}

// ---------------------------------------------------------------------------
// Errors and the per-item result (docs/design.md §2.2)
// ---------------------------------------------------------------------------

/// A `put_one` failure. `not_found` marks "the operand does not exist",
/// which `-f` silences (rm compatibility) instead of counting as a failure.
#[derive(Debug)]
struct PutErr {
    msg: String,
    not_found: bool,
}

impl std::fmt::Display for PutErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl From<&str> for PutErr {
    fn from(msg: &str) -> Self {
        PutErr {
            msg: msg.to_string(),
            not_found: false,
        }
    }
}

impl From<String> for PutErr {
    fn from(msg: String) -> Self {
        PutErr {
            msg,
            not_found: false,
        }
    }
}

impl From<io::Error> for PutErr {
    fn from(e: io::Error) -> Self {
        PutErr {
            // `-f` ignores a missing operand the way `rm -f` does
            // (docs/design.md §1). GNU rm's `nonexistent_file_errno` treats
            // ENOTDIR the same as ENOENT: a path whose parent component
            // turned out not to be a directory is just as gone as one that
            // never existed (docs/design.md §1). This does not cover the trailing-slash
            // refusals in `put_one` (`'X/' names a symbolic link`, `Not a
            // directory` for a non-directory operand itself): those are
            // rip's own deliberate refusals, not this conversion.
            not_found: matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ),
            msg: e.to_string(),
        }
    }
}

fn not_found(msg: &str) -> PutErr {
    PutErr {
        msg: msg.to_string(),
        not_found: true,
    }
}

/// Converts an owned `topdir_trash` error into `&'static str`, so it unifies
/// with the string-literal reasons in `put_one`'s placement match. Bounded:
/// at most one leak per operand that fails to get or create a topdir trash.
fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

enum Done {
    Moved(PathBuf),
    Copied(PathBuf, u64),
    Declined,
}

impl Done {
    /// `-v` output (design §2.2: goes to stdout). `dest` embeds the item's
    /// trashed name, which carries the operand's own (possibly hostile)
    /// bytes verbatim aside from a collision suffix, so it goes through
    /// `escape` the same as `arg` (docs/design.md §0 invariant 10: human output
    /// never writes an untrusted name raw to the terminal).
    fn print(&self, arg: &Path) {
        match self {
            Done::Moved(dest) => println!("trashed '{}' -> {}", escape(arg), escape(dest)),
            Done::Copied(dest, size) => {
                println!(
                    "copied '{}' ({}) -> {}",
                    escape(arg),
                    human(*size),
                    escape(dest)
                )
            }
            Done::Declined => {}
        }
    }
}

/// What a bare `rip FILE...` run was asked to do, resolved once from the
/// rm-style flags (`main.rs` builds it from `Cli`).
pub struct PutOpts {
    pub files: Vec<PathBuf>,
    pub prompt: Prompt,
    /// `-f`: silence missing operands and skip the large-copy prompt. It
    /// has already suppressed `-i`/`-I` by the time it lands here (`prompt`
    /// is then `Prompt::None`).
    pub force: bool,
    pub verbose: bool,
}

/// The one interactive mode in effect; `-f` beats both, and `-i` beats `-I`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prompt {
    /// `-i`: ask before each item.
    EachItem,
    /// `-I`: ask once before more than three items or any directory.
    OnceForBatch,
    None,
}

// ---------------------------------------------------------------------------
// Flow
// ---------------------------------------------------------------------------

pub fn run(cx: &Cx, opts: &PutOpts) -> Result<bool, String> {
    if opts.prompt == Prompt::OnceForBatch
        && (opts.files.len() > 3
            || opts
                .files
                .iter()
                .any(|f| std::fs::symlink_metadata(f).is_ok_and(|m| m.is_dir())))
        && !confirm(&format!("trash {} arguments?", opts.files.len()), "-f")?
    {
        return Ok(true);
    }

    let mut s = Session::new(cx)?;
    let mut ok = true;
    for arg in &opts.files {
        match put_one(cx, opts, &mut s, arg) {
            Ok(done) => {
                if opts.verbose {
                    done.print(arg);
                }
            }
            Err(e) if opts.force && e.not_found => {}
            Err(e) => {
                eprintln!("rip: cannot trash '{}': {e}", escape(arg));
                ok = false;
            }
        }
    }
    Ok(ok)
}

/// Splits `arg` (raw bytes, so a non-UTF-8 operand works) into
/// `(parent, last_component, had_trailing_slash)`. An empty operand is
/// treated as missing (`ENOENT`); `/`, `.`, `..` and `foo/.` are refused:
/// `Path::file_name` would hide the `foo/.` case, so this works on the raw
/// bytes instead.
fn split_arg(arg: &Path) -> Result<(PathBuf, OsString, bool), PutErr> {
    let bytes = arg.as_os_str().as_bytes();
    if bytes.is_empty() {
        return Err(not_found("No such file or directory"));
    }
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    let slash = end != bytes.len();
    if end == 0 {
        return Err("'/': refusing to trash the root directory".into());
    }
    let trimmed = &bytes[..end];
    let (parent, last) = match trimmed.iter().rposition(|&b| b == b'/') {
        Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
        None => (&b"."[..], trimmed),
    };
    if matches!(last, b"." | b"..") {
        return Err(format!(
            "'{}': refusing to trash '.' or '..'",
            escape(OsStr::from_bytes(trimmed))
        )
        .into());
    }
    let parent = if parent.is_empty() { &b"/"[..] } else { parent };
    Ok((
        PathBuf::from(OsStr::from_bytes(parent)),
        OsStr::from_bytes(last).to_owned(),
        slash,
    ))
}

fn put_one(cx: &Cx, opts: &PutOpts, s: &mut Session, arg: &Path) -> Result<Done, PutErr> {
    let (parent, name, slash) = split_arg(arg)?;
    let mut p = match s.parent.take().filter(|p| p.is_current(&parent)) {
        Some(p) => p,
        None => s.open_parent(cx, parent)?,
    };
    let done = put_in(cx, opts, s, &mut p, arg, &name, slash);
    s.parent = Some(p);
    done
}

/// Trashes `name` in directory `p`. `arg` is the whole operand.
fn put_in(
    cx: &Cx,
    opts: &PutOpts,
    s: &mut Session,
    p: &mut Parent,
    arg: &Path,
    name: &OsStr,
    slash: bool,
) -> Result<Done, PutErr> {
    let path = p.path.join(name);
    let st = sys::stat_at(&p.fd, name)?; // lstat: a symlink is trashed as a link
    if slash && !st.is_dir() {
        return Err(if st.is_symlink() {
            "'X/' names a symbolic link; to trash the link, drop the trailing '/'"
        } else {
            "Not a directory"
        }
        .into());
    }

    let own = cx
        .mounts
        .by_id(st.id.mnt)
        .ok_or("its mount is not in /proc/self/mountinfo")?;
    // A read-only mount is refused outright, the way `rm` is (docs/design.md
    // §3): never routed around through some other, writable alias of the
    // same subvolume. The copy fallback already refuses the same way
    // (`removable_top_checks`'s accessat check), so this keeps both
    // placement paths consistent.
    if own.ro {
        return Err("its filesystem is read-only".into());
    }
    if let Some(why) = mounts::mount_conflict(&cx.mounts, own, &path, st.is_mount_root()) {
        return Err(format!("it {why}; not trashing it").into());
    }
    if let Some(t) = s.trash_at(st.id).or(p.trash.as_deref()) {
        return Err(format!(
            "it is inside the trash at {}; use `rip purge` to delete it",
            t.display()
        )
        .into());
    }
    if let Some(t) = s.contains_trash(&cx.mounts, own, &path) {
        return Err(format!("it contains the trash directory {}", t.display()).into());
    }

    if opts.prompt == Prompt::EachItem && !confirm(&format!("trash '{}'?", escape(arg)), "-f")? {
        return Ok(Done::Declined);
    }

    let date = s.date;
    let why = match choose(st.id.dev, own.fs, s.home_dev, s.home_fs) {
        Choice::Home => {
            let home = s.home();
            if p.route.is_none() {
                p.route = sys::route(&cx.mounts, &p.path, p.id, &s.home_files, home.files_id)?;
            }
            match &p.route {
                Some((from, to)) => match move_in(home, from, name, to, &path, date) {
                    Ok(n) => return Ok(Done::Moved(home.path.join("files").join(n))),
                    Err(e) if e.raw_os_error() == Some(Errno::XDEV.raw_os_error()) => {
                        "the rename crossed a filesystem boundary"
                    }
                    Err(e) => return Err(e.into()),
                },
                None => "no mount shows both it and the home trash",
            }
        }
        Choice::Topdir => {
            let is_current = |t: &Trash| {
                t.id.mnt == own.id
                    && t.id.dev == st.id.dev
                    && sys::stat_at(CWD, t.path.join("files")).is_ok_and(|m| m.id == t.files_id)
            };
            let found = match p.topdir.filter(|&i| is_current(&s.trashes[i])) {
                Some(i) => Ok(i),
                None => topdir_trash(own, &st, cx.uid, &path).map(|t| s.add(t)),
            };
            match found {
                Ok(i) => {
                    p.topdir = Some(i);
                    let t = &s.trashes[i];
                    match move_in(t, &p.fd, name, &t.files, &path, date) {
                        Ok(n) => return Ok(Done::Moved(t.path.join("files").join(n))),
                        Err(e) if e.raw_os_error() == Some(Errno::XDEV.raw_os_error()) => {
                            "the rename crossed a filesystem boundary"
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(TopdirErr::Refuse(msg)) => return Err(msg.into()),
                Err(TopdirErr::Unusable(msg)) => leak(msg),
            }
        }
        Choice::Fallback(why) => why,
    };
    copy_to_home(cx, opts, s, &p.fd, name, &path, &st, why)
}

// ---------------------------------------------------------------------------
// Reservation and the rename path (docs/design.md §5.1)
// ---------------------------------------------------------------------------

fn move_in(
    t: &Trash,
    from: &OwnedFd,
    name: &OsStr,
    to: &OwnedFd,
    path: &Path,
    date: civil::DateTime,
) -> io::Result<OsString> {
    let _lock = sys::lock(&t.dir, Lock::Shared)?; // empty cannot remove the reserved info meanwhile
    let field = info::path_field(t.scope, &t.base, path);
    let mut r = trash::reserve(t, name, info::encode(&field, date))?;
    loop {
        match sys::rename_noreplace(from, name, to, r.name()) {
            Ok(()) => return Ok(r.commit()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => r.advance()?,
            Err(e) => return Err(e), // EXDEV, EACCES, EPERM (sticky), EBUSY, EINVAL: r drops, info unlinked
        }
    }
}

// ---------------------------------------------------------------------------
// Cross-filesystem copy into the home trash (docs/design.md §5.2)
// ---------------------------------------------------------------------------

fn removal_summary(rm: &Removal) -> String {
    rm.kept
        .iter()
        .map(|(p, why)| format!("{}: {why}", escape(p)))
        .collect::<Vec<_>>()
        .join("; ")
}

#[allow(clippy::too_many_arguments)]
fn copy_to_home(
    cx: &Cx,
    opts: &PutOpts,
    s: &Session,
    pfd: &OwnedFd,
    name: &OsStr,
    path: &Path,
    st: &Meta,
    why: &str,
) -> Result<Done, PutErr> {
    if cx.cfg.fallback == Fallback::Refuse {
        return Err(format!(
            "no usable trash on its filesystem ({why}); left it untouched (fallback = \"refuse\" in {})",
            cx.cfg.source.display()
        )
        .into());
    }

    let mut w = sys::walk(pfd.as_fd(), name, Check::Removable { uid: cx.uid })?; // one pass, before any write
    if let Some(p) = w.problem {
        return Err(format!("{p}; not copying it").into());
    }
    if !opts.force
        && w.size > cx.cfg.copy_threshold
        && !confirm(
            &format!(
                "'{}' ({}) has no usable trash on its filesystem ({why}). Copy it into {} and delete the original?",
                escape(path),
                human(w.size),
                s.home().path.display()
            ),
            "-f",
        )?
    {
        return Ok(Done::Declined);
    }
    eprintln!(
        "rip: '{}' has no usable trash on its filesystem ({why}); copying {} into the home trash",
        escape(path),
        human(w.size)
    );

    let home = s.home();
    let _lock = sys::lock(&home.dir, Lock::Shared)?; // held for the whole copy: empty waits
    let staging = trash::staging(home)?;
    let bx = sys::make_box(staging.as_fd(), "put", home.id.mnt)?; // dropped before _lock: removed under it

    // 1. Copy. The source is only read. No info exists yet, so a long copy
    // leaves nothing dangling.
    sys::cp_archive(pfd.as_fd(), name, bx.fd().as_fd(), OsStr::new("item"))
        .map_err(|e| format!("copying into the home trash failed: {e}; left it untouched"))?;

    // 1b. Verify: walk what `cp` actually produced, so step 5 below deletes
    // a source entry only where the trash demonstrably holds a copy of it at
    // the same relative path -- not merely one whose inode, size and mtime
    // still match something the pre-copy walk saw somewhere in the tree
    // (docs/design.md §5.2: a concurrent rename during the copy must not
    // authorize deleting an entry `cp` never actually copied).
    w.manifest
        .verify_copy(bx.fd().as_fd(), OsStr::new("item"))
        .map_err(|e| format!("could not verify the copy: {e}; left it untouched"))?;

    // 2. Reserve, 3. publish with NOREPLACE.
    let mut r = trash::reserve(
        home,
        name,
        info::encode(path.as_os_str().as_bytes(), s.date),
    )?;
    loop {
        match sys::rename_noreplace(bx.fd(), OsStr::new("item"), &home.files, r.name()) {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => r.advance()?,
            Err(e) => return Err(e.into()),
        }
    }
    let n = r.commit();
    // The entry's own identity, captured immediately after publishing it:
    // if the source turns out not to be removable below, the rollback must
    // discard exactly this entry, not whatever a concurrent restore or put
    // has since done with the name `n` (docs/design.md §5.2 -- the same race
    // restore.rs's own copy-back rollback closes with `discard_verified`,
    // docs/design.md §5.3).
    let published = sys::stat_at(&home.files, &n)
        .ok()
        .map(|m| m.id)
        .zip(trash::reread_info(home, &n));
    bx.finish();

    // 4. The copy, its info and the rename are on disk before any source
    // byte is removed.
    sys::syncfs(&home.files)?;

    // 5. Delete only what the walk saw, unchanged, through the same parent
    // fd cp copied from.
    let rm = sys::remove_tree(
        pfd.as_fd(),
        name,
        &Remove {
            mnt: st.id.mnt,
            policy: Policy::Source(&w.manifest),
        },
    );
    if !rm.removed_any {
        // Nothing gone: no duplicate stays behind. Tied to `published` so a
        // name reused by someone else in the meantime is never deleted in
        // this entry's place; if identity could not even be captured
        // right after commit, there is nothing safe to discard by name.
        if let Some((entry, info)) = &published {
            trash::discard_verified(home, &cx.mounts, &n, Some((*entry, info)))?;
        }
        return Err(format!(
            "it changed while it was copied; left it untouched ({})",
            removal_summary(&rm)
        )
        .into());
    }
    if !rm.kept.is_empty() {
        return Err(format!(
            "the trash holds a complete copy ({}); these source entries were kept: {}",
            escape(home.path.join("files").join(&n)),
            removal_summary(&rm)
        )
        .into());
    }
    Ok(Done::Copied(home.path.join("files").join(n), w.size))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ---- choose() (docs/design.md §3.1) ----

    #[test]
    fn choose_same_dev_is_home() {
        let home_dev = Dev(1, 0);
        let home_fs = FsId(8, 0);
        assert!(matches!(
            choose(home_dev, FsId(8, 1), home_dev, home_fs),
            Choice::Home
        ));
    }

    #[test]
    fn choose_same_fs_other_dev_is_fallback() {
        let home_dev = Dev(1, 0);
        let home_fs = FsId(8, 0);
        let src_dev = Dev(1, 1); // a different subvolume of the same filesystem
        assert!(matches!(
            choose(src_dev, home_fs, home_dev, home_fs),
            Choice::Fallback(_)
        ));
    }

    #[test]
    fn choose_other_fs_is_topdir() {
        let home_dev = Dev(1, 0);
        let home_fs = FsId(8, 0);
        assert!(matches!(
            choose(Dev(2, 0), FsId(9, 0), home_dev, home_fs),
            Choice::Topdir
        ));
    }

    // ---- choose_topdir() (docs/design.md §3.1) ----

    fn is_sticky_dir(e: Entry) -> bool {
        matches!(e, Entry::Dir { sticky: true, .. })
    }

    fn owned_by(e: Entry, uid: u32) -> bool {
        matches!(e, Entry::Dir { uid: u, .. } if u == uid)
    }

    fn usable(e: Entry, uid: u32) -> bool {
        matches!(e, Entry::Missing) || owned_by(e, uid)
    }

    fn entries() -> [Entry; 6] {
        [
            Entry::Missing,
            Entry::Dir {
                uid: 1000,
                sticky: true,
            },
            Entry::Dir {
                uid: 1000,
                sticky: false,
            },
            Entry::Dir {
                uid: 2000,
                sticky: true,
            },
            Entry::Dir {
                uid: 2000,
                sticky: false,
            },
            Entry::Other,
        ]
    }

    #[test]
    fn choose_topdir_never_returns_a_directory_owned_by_another_uid() {
        let uid = 1000;
        for admin in entries() {
            for admin_uid in entries() {
                for user in entries() {
                    if let Ok(Pick::Admin) = choose_topdir(admin, admin_uid, user, uid) {
                        assert!(
                            usable(admin_uid, uid),
                            "Admin picked with an unusable admin_uid: {admin_uid:?}"
                        );
                    }
                    if let Ok(Pick::User) = choose_topdir(admin, admin_uid, user, uid) {
                        assert!(
                            usable(user, uid),
                            "User picked with an unusable user: {user:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn choose_topdir_picks_admin_only_if_sticky() {
        let uid = 1000;
        for admin in entries() {
            for admin_uid in entries() {
                for user in entries() {
                    if let Ok(Pick::Admin) = choose_topdir(admin, admin_uid, user, uid) {
                        assert!(
                            is_sticky_dir(admin),
                            "Admin picked without a sticky .Trash: {admin:?}"
                        );
                    }
                }
            }
        }
    }

    /// What `Pick` no longer spells out: the picked directory is reused when
    /// it was found as a directory and created only when it was missing --
    /// and anything else there is refused, never followed.
    #[test]
    fn open_or_mkdir_reuses_a_found_dir_and_creates_only_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let top = sys::open_dir(CWD, dir.path()).unwrap();
        std::fs::create_dir(dir.path().join("have")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("have"), dir.path().join("link")).unwrap();

        let have = find_dir(&top, OsStr::new("have"));
        assert!(matches!(have, Found::Dir(..)));
        let fd = have.open_or_mkdir(&top, OsStr::new("have")).unwrap();
        let have_id = sys::stat_at(&top, "have").unwrap().id;
        assert!(sys::ident(&fd).unwrap().same_file(&have_id));

        let new = find_dir(&top, OsStr::new("new"));
        assert!(matches!(new, Found::Missing));
        let fd = new.open_or_mkdir(&top, OsStr::new("new")).unwrap();
        let m = sys::stat_at(&top, "new").unwrap();
        assert!(m.is_dir() && sys::ident(&fd).unwrap().same_file(&m.id));
        assert_eq!(m.mode & 0o777, 0o700);

        let link = find_dir(&top, OsStr::new("link"));
        assert!(matches!(link, Found::Other));
        assert!(link.open_or_mkdir(&top, OsStr::new("link")).is_err());
    }

    #[test]
    fn choose_topdir_falls_to_method_2_exactly_when_method_1_is_invalid() {
        let uid = 1000;
        for admin in entries() {
            for admin_uid in entries() {
                for user in entries() {
                    let method1_valid = is_sticky_dir(admin) && usable(admin_uid, uid);
                    let result = choose_topdir(admin, admin_uid, user, uid);
                    let picked_admin = matches!(result, Ok(Pick::Admin));
                    assert_eq!(
                        picked_admin, method1_valid,
                        "admin={admin:?} admin_uid={admin_uid:?} user={user:?} -> {result:?}"
                    );
                    if !method1_valid {
                        // Falls through to method 2's own outcome exactly.
                        match result {
                            Ok(Pick::User) => assert!(usable(user, uid)),
                            Err(_) => assert!(!usable(user, uid)),
                            Ok(Pick::Admin) => unreachable!(),
                        }
                    }
                }
            }
        }
    }

    // ---- split_arg ----

    #[test]
    fn split_arg_root_is_refused() {
        assert!(split_arg(Path::new("/")).is_err());
        assert!(split_arg(Path::new("///")).is_err());
    }

    #[test]
    fn split_arg_dot_and_dotdot_are_refused() {
        assert!(split_arg(Path::new(".")).is_err());
        assert!(split_arg(Path::new("..")).is_err());
        assert!(split_arg(Path::new("foo/.")).is_err());
    }

    #[test]
    fn split_arg_trailing_slashes_set_the_flag() {
        let (parent, name, slash) = split_arg(Path::new("a//")).unwrap();
        assert_eq!(parent, Path::new("."));
        assert_eq!(name, OsStr::new("a"));
        assert!(slash);
    }

    #[test]
    fn split_arg_dash_is_a_plain_file() {
        let (parent, name, slash) = split_arg(Path::new("-")).unwrap();
        assert_eq!(parent, Path::new("."));
        assert_eq!(name, OsStr::new("-"));
        assert!(!slash);
    }

    #[test]
    fn split_arg_ordinary_absolute_path() {
        let (parent, name, slash) = split_arg(Path::new("/a/b/c")).unwrap();
        assert_eq!(parent, Path::new("/a/b"));
        assert_eq!(name, OsStr::new("c"));
        assert!(!slash);
    }

    #[test]
    fn split_arg_empty_is_not_found() {
        let err = split_arg(Path::new("")).unwrap_err();
        assert!(err.not_found);
    }

    #[test]
    fn split_arg_root_relative_name_has_root_parent() {
        let (parent, name, _) = split_arg(Path::new("/x")).unwrap();
        assert_eq!(parent, Path::new("/"));
        assert_eq!(name, OsStr::new("x"));
    }
}
