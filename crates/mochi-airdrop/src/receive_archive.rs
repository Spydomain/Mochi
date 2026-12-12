//! File handling for an already authorized incoming AirDrop upload.
//! Reads ODC directly so that no archive library can silently pad an
//! interrupted file to its advertised length.
#![forbid(unsafe_code)]

use std::{
    cell::Cell,
    collections::BTreeMap,
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    os::fd::OwnedFd,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use flate2::{bufread::GzDecoder, Decompress, FlushDecompress, Status};
use rustix::{
    fs::{self as posix, AtFlags, Mode, OFlags},
    io::Errno,
};

const BLOCK_MAX: usize = 16 * 1024 * 1024; // Both encoded and decoded DVZip blocks.
const BODY_MAX: u64 = 1_000_000_000_000;
const SPACE_RESERVE: u64 = 256 * 1024 * 1024;
const SPACE_CHECK: u64 = 8 * 1024 * 1024;
const TAIL_MAX: usize = 64 * 1024;
const MEMBER_MAX: usize = 10_000;
const TREE_MAX: usize = 40_000;
const HEADER: usize = 76;
const BUF: usize = 64 * 1024;
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const PRIVATE_DIR: Mode = PRIVATE_FILE.union(Mode::XUSR);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    DvZip,
    /// Legacy senders send either plain or gzip-wrapped ODC.
    Cpio,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Integrity {
    Complete,
    Interrupted,
    Rejected,
}

#[derive(Debug)]
pub struct Received {
    pub integrity: Integrity,
    pub published: Vec<PathBuf>,
    pub recovery: Option<PathBuf>,
    pub wire_bytes: u64,
    pub decoded_bytes: u64,
}

/// Counts actual body bytes. A receiver may interrupt on cancellation by
/// returning false. The incomplete archive then stays private.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counters {
    pub wire_bytes: u64,
    pub decoded_bytes: u64,
    /// The body is no longer being read; verified files are being published.
    pub verifying: bool,
}

/// A workspace lives in a private cache directory. Only this invocation's
/// approved destination is opened, and links in that destination are never
/// followed. The caller, not this API, authorizes the transfer.
pub fn receive(
    source: impl Read,
    format: Format,
    incoming: &Path,
    destination: &Path,
    recovery: &Path,
    mut progress: impl FnMut(Counters) -> bool,
) -> io::Result<Received> {
    let incoming_dir = private_dir(incoming)?;
    let dest = open_directory(destination, false)?;
    let temp = tempfile::Builder::new()
        .prefix("receive-")
        .tempdir_in(incoming)?;
    let working = posix::open(temp.path(), DIR, Mode::empty())?;
    let stats = Space {
        dir: &incoming_dir,
        used: Cell::new(0),
        next_check: Cell::new(0),
    };
    let counts = Cell::new(Counters::default());
    let cancelled = Cell::new(false);
    let raw_name = match format {
        Format::DvZip => "upload.dvzip",
        Format::Cpio => "upload.cpio",
    };
    let raw = private_file(&working, raw_name)?;
    let mut spool = BufReader::with_capacity(
        BUF,
        Spool {
            source,
            raw,
            stats: &stats,
            counts: &counts,
            cancelled: &cancelled,
            progress: &mut progress,
            updated: Instant::now(),
        },
    );
    let mut tree = Tree::new(&working, &stats, &counts);
    let parsed = match format {
        Format::DvZip => parse(&mut DvZip::new(&mut spool), &mut tree),
        Format::Cpio => legacy(&mut spool, &mut tree),
    };
    // If the filesystem stops accepting writes, the verified path is
    // closed, but keep the bytes already in the private workspace.
    let mut integrity = match (parsed, spool.get_mut().raw.sync_data()) {
        (Ok(value), Ok(())) => value,
        _ => Integrity::Rejected,
    };
    let mut counters = counts.get();
    counters.verifying = integrity != Integrity::Rejected;
    let finish_requested = (spool.get_mut().progress)(counters);
    if cancelled.get() || !finish_requested {
        integrity = Integrity::Rejected;
    }
    drop(spool);

    let mut published = Vec::new();
    let mut sidecars = Vec::new();
    for (path, entry) in &tree.items {
        match entry {
            Entry::File {
                slot,
                complete: true,
            } if path.sidecar() => sidecars.push((path, *slot)),
            Entry::File {
                slot,
                complete: true,
            } if integrity != Integrity::Rejected && !path.metadata() => {
                let path = path.user_path(false);
                let Some((name, parents)) = path.split_last() else {
                    continue;
                };
                let output = make_dirs(&dest, parents)
                    .and_then(|out| put(&working, &slot.to_string(), &out, name, true));
                match output {
                    Ok(base) => published.push(parents.iter().collect::<PathBuf>().join(base)),
                    // A local filesystem collision/error must not delete
                    // an otherwise valid accepted upload.
                    Err(_) => integrity = Integrity::Interrupted,
                }
            }
            Entry::Dir {
                explicit: true,
                empty: true,
            } if integrity == Integrity::Complete && !path.metadata() => {
                let parts = path.user_path(true);
                if !parts.is_empty() {
                    match make_dirs(&dest, parts) {
                        Ok(_) => published.push(parts.iter().collect()),
                        Err(_) => integrity = Integrity::Interrupted,
                    }
                }
            }
            _ => (),
        }
    }
    // A wrapper or a tree of metadata alone is not a delivered upload.
    if integrity == Integrity::Complete && published.is_empty() {
        integrity = Integrity::Interrupted;
    }
    let preserve = || -> io::Result<PathBuf> {
        let _recovery_dir = private_dir(recovery)?;
        let saved = tempfile::Builder::new()
            .prefix("receive-")
            .tempdir_in(recovery)?;
        let target = posix::open(saved.path(), DIR, Mode::empty())?;
        if integrity != Integrity::Complete {
            put(&working, raw_name, &target, raw_name, false)?;
            for (path, entry) in &tree.items {
                if let Entry::File { slot, complete } = entry {
                    let category = if *complete { "files" } else { "partials" };
                    let root = make_dirs(&target, &[category.to_owned()])?;
                    let (name, parents) = path.0.split_last().expect("every file has a name");
                    put(
                        &working,
                        &slot.to_string(),
                        &make_dirs(&root, parents)?,
                        name,
                        false,
                    )?;
                }
            }
        } else {
            let root = make_dirs(&target, &["files".into()])?;
            for (path, slot) in &sidecars {
                let (name, parents) = path.0.split_last().expect("every file has a name");
                put(
                    &working,
                    &slot.to_string(),
                    &make_dirs(&root, parents)?,
                    name,
                    false,
                )?;
            }
        }
        // Keep the directory FD open until the unique reservation is kept.
        posix::fsync(&target)?;
        Ok(saved.keep())
    };
    let saved = if integrity != Integrity::Complete || !sidecars.is_empty() {
        Some(preserve().unwrap_or_else(|_| {
            // A full or unavailable state filesystem must not silently
            // remove the only remaining copy of a received payload.
            let entries = tree
                .items
                .iter()
                .filter_map(|(path, item)| match item {
                    Entry::File { slot, complete } => Some(serde_json::json!({
                        "path": path.0, "file": slot.to_string(), "complete": complete,
                    })),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if let Ok(mut file) = private_file(&working, "recovery.json") {
                let _ = serde_json::to_writer(&mut file, &entries);
            }
            temp.keep()
        }))
    } else {
        None
    };
    Ok(Received {
        integrity,
        published,
        recovery: saved,
        wire_bytes: counters.wire_bytes,
        decoded_bytes: counters.decoded_bytes,
    })
}

fn rejected() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn legacy(read: &mut impl Read, tree: &mut Tree<'_>) -> io::Result<Integrity> {
    let mut prefix = [0; 2];
    let count = read_prefix(read, &mut prefix)?;
    let mut wire = BufReader::with_capacity(BUF, (&prefix[..count]).chain(read));
    if count == 2 && prefix == [0x1f, 0x8b] {
        let mut gzip = GzDecoder::new(&mut wire);
        match parse(&mut gzip, tree)? {
            Integrity::Complete if gzip.into_inner().fill_buf()?.is_empty() => {
                Ok(Integrity::Complete)
            }
            // No prefix of a gzip stream is checksum-verified.
            _ => Ok(Integrity::Rejected),
        }
    } else {
        parse(&mut wire, tree)
    }
}

struct Space<'a> {
    dir: &'a OwnedFd,
    used: Cell<u64>,
    next_check: Cell<u64>,
}

impl Space<'_> {
    fn account(&self, n: usize) -> io::Result<()> {
        let used = self.used.get().checked_add(n as u64).ok_or_else(rejected)?;
        if used >= self.next_check.get() {
            let stat = posix::fstatvfs(self.dir)?;
            if stat.f_bavail.saturating_mul(stat.f_frsize) < SPACE_RESERVE + SPACE_CHECK {
                return Err(io::ErrorKind::StorageFull.into());
            }
            self.next_check.set(used + SPACE_CHECK);
        }
        self.used.set(used);
        Ok(())
    }
}

struct Spool<'a, R, F> {
    source: R,
    raw: File,
    stats: &'a Space<'a>,
    counts: &'a Cell<Counters>,
    cancelled: &'a Cell<bool>,
    progress: &'a mut F,
    updated: Instant,
}

impl<R: Read, F: FnMut(Counters) -> bool> Read for Spool<'_, R, F> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let mut count = self.counts.get();
        if self.cancelled.get() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let bound = output.len().min(BUF);
        let n = self.source.read(&mut output[..bound])?;
        count.wire_bytes += n as u64;
        if count.wire_bytes > BODY_MAX {
            return Err(rejected());
        }
        self.stats.account(n)?;
        self.raw.write_all(&output[..n])?;
        self.counts.set(count);
        if self.updated.elapsed() >= Duration::from_millis(200) {
            self.updated = Instant::now();
            if !(self.progress)(count) {
                self.cancelled.set(true);
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
        }
        Ok(n)
    }
}

struct DvZip<R> {
    source: R,
    decoded: Vec<u8>,
    at: usize,
    end: bool,
    interrupted: bool,
}

impl<R: Read> DvZip<R> {
    fn new(source: R) -> Self {
        Self {
            source,
            decoded: Vec::new(),
            at: 0,
            end: false,
            interrupted: false,
        }
    }

    fn next_frame(&mut self) -> io::Result<()> {
        let mut word = [0; 4];
        if read_prefix(&mut self.source, &mut word[..1])? == 0 {
            self.end = true;
            return Ok(());
        }
        self.source.read_exact(&mut word[1..])?;
        let word = u32::from_be_bytes(word);
        let len = (word & 0x7fff_ffff) as usize;
        if len > BLOCK_MAX {
            return Err(rejected());
        }
        if word == 0 {
            if self.source.read(&mut [0; 1])? != 0 {
                return Err(rejected());
            }
            self.end = true;
        } else if len == 0 {
            return Err(rejected());
        } else if word >> 31 == 1 {
            self.decoded.resize(len, 0);
            let actual = read_prefix(&mut self.source, &mut self.decoded)?;
            self.decoded.truncate(actual);
            self.interrupted = actual != len;
        } else {
            let mut encoded = vec![0; len];
            self.source.read_exact(&mut encoded)?;
            let mut zlib = Decompress::new(true);
            self.decoded.reserve(BLOCK_MAX + 1);
            if zlib
                .decompress_vec(&encoded, &mut self.decoded, FlushDecompress::Finish)
                .map_err(|_| rejected())?
                != Status::StreamEnd
                || zlib.total_in() != len as u64
                || self.decoded.len() > BLOCK_MAX
            {
                return Err(rejected());
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for DvZip<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.at == self.decoded.len() && !self.end {
            if self.interrupted {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.decoded.clear();
            self.at = 0;
            self.next_frame()?;
        }
        let n = output.len().min(self.decoded.len() - self.at);
        output[..n].copy_from_slice(&self.decoded[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

fn read_prefix(read: &mut impl Read, output: &mut [u8]) -> io::Result<usize> {
    let mut at = 0;
    while at < output.len() {
        match read.read(&mut output[at..]) {
            Ok(0) => break,
            Ok(n) => at += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(at)
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct Relative(Vec<String>);

impl Relative {
    fn parse(name: &str) -> io::Result<Self> {
        let normalized = name.replace('\\', "/");
        if normalized.starts_with('/') || name.chars().any(char::is_control) {
            return Err(rejected());
        }
        let mut parts = Vec::new();
        for part in normalized
            .split('/')
            .filter(|part| !matches!(*part, "" | "."))
        {
            if part == ".." || part.len() > 255 || parts.len() == 24 {
                return Err(rejected());
            }
            parts.push(part.to_owned());
        }
        Ok(Self(parts))
    }

    fn sidecar(&self) -> bool {
        self.0
            .last()
            .and_then(|part| Path::new(part).extension())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("aae"))
    }

    fn metadata(&self) -> bool {
        self.sidecar()
            || self
                .0
                .iter()
                .any(|part| part == "__MACOSX" || part.starts_with("._"))
            || self.0.last().is_some_and(|part| {
                matches!(
                    part.as_str(),
                    ".DS_Store" | ".com.apple.containermanagerd.metadata.plist"
                )
            })
    }

    fn user_path(&self, directory: bool) -> &[String] {
        let end = self.0.len() - usize::from(!directory);
        let after = self.0[..end].iter().rposition(|part| {
            part.starts_with("PHMediaFormatConversionRequest-")
                || part.starts_with("NSIRD_AirDrop_")
                || part.ends_with(".pvt")
        });
        &self.0[after.map_or(0, |index| index + 1)..]
    }
}

enum Entry {
    Dir { explicit: bool, empty: bool },
    File { slot: usize, complete: bool },
}

struct Tree<'a> {
    root: &'a OwnedFd,
    stats: &'a Space<'a>,
    counts: &'a Cell<Counters>,
    items: BTreeMap<Relative, Entry>,
    members: usize,
}

impl<'a> Tree<'a> {
    fn new(root: &'a OwnedFd, stats: &'a Space<'a>, counts: &'a Cell<Counters>) -> Self {
        Self {
            root,
            stats,
            counts,
            items: BTreeMap::new(),
            members: 0,
        }
    }

    fn record(&mut self, path: Relative, directory: bool) -> io::Result<Option<File>> {
        self.members += 1;
        if self.members > MEMBER_MAX {
            return Err(rejected());
        }
        if path.0.is_empty() {
            return if directory { Ok(None) } else { Err(rejected()) };
        }
        for i in 1..path.0.len() {
            match self
                .items
                .entry(Relative(path.0[..i].to_vec()))
                .or_insert(Entry::Dir {
                    explicit: false,
                    empty: false,
                }) {
                Entry::Dir { empty, .. } => *empty = false,
                Entry::File { .. } => return Err(rejected()),
            }
        }
        if self.items.len() >= TREE_MAX {
            return Err(rejected());
        }
        if directory {
            match self.items.entry(path).or_insert(Entry::Dir {
                explicit: false,
                empty: true,
            }) {
                Entry::Dir { explicit, .. } if !*explicit => {
                    *explicit = true;
                    Ok(None)
                }
                _ => Err(rejected()),
            }
        } else {
            if self.items.contains_key(&path) {
                return Err(rejected());
            }
            let slot = self.members;
            let stage = private_file(self.root, &slot.to_string())?;
            self.items.insert(
                path,
                Entry::File {
                    slot,
                    complete: false,
                },
            );
            Ok(Some(stage))
        }
    }

    fn bytes(&self, len: usize) -> io::Result<()> {
        let mut count = self.counts.get();
        count.decoded_bytes = count
            .decoded_bytes
            .checked_add(len as u64)
            .ok_or_else(rejected)?;
        if count.decoded_bytes > BODY_MAX {
            return Err(rejected());
        }
        self.counts.set(count);
        Ok(())
    }
}

fn octal(bytes: &[u8]) -> Option<u64> {
    bytes.iter().try_fold(0u64, |value, &digit| {
        value
            .checked_mul(8)?
            .checked_add(u64::from(digit.checked_sub(b'0').filter(|&n| n < 8)?))
    })
}

fn parse(read: &mut impl Read, tree: &mut Tree<'_>) -> io::Result<Integrity> {
    match parse_records(read, tree) {
        Ok(()) => Ok(Integrity::Complete),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(Integrity::Rejected),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(Integrity::Interrupted)
        }
        Err(e) => Err(e),
    }
}

fn parse_records(read: &mut impl Read, tree: &mut Tree<'_>) -> io::Result<()> {
    let mut header = [0; HEADER];
    let mut scratch = [0; BUF];
    loop {
        read.read_exact(&mut header)?;
        tree.bytes(HEADER)?;
        if &header[..6] != b"070707" {
            return Err(rejected());
        }
        let size = octal(&header[65..76]).ok_or_else(rejected)?;
        let mode = octal(&header[18..24]).ok_or_else(rejected)? & 0o170000;
        let namesize = octal(&header[59..65])
            .filter(|v| (1..=8192).contains(v))
            .ok_or_else(rejected)? as usize;
        read.read_exact(&mut scratch[..namesize])?;
        tree.bytes(namesize)?;
        let bytes = &scratch[..namesize];
        let name = std::str::from_utf8(bytes.strip_suffix(&[0]).ok_or_else(rejected)?)
            .map_err(|_| rejected())?;
        if name == "TRAILER!!!" && size == 0 {
            let n = read_prefix(read, &mut scratch)?;
            tree.bytes(n)?;
            if scratch[..n].iter().any(|&b| b != 0) || n > TAIL_MAX || read.read(&mut [0; 1])? != 0
            {
                return Err(rejected());
            }
            return Ok(());
        }
        let directory = mode == 0o040000 && size == 0;
        if !directory && mode != 0o100000 {
            return Err(rejected());
        }
        let path = Relative::parse(name)?;
        let Some(mut file) = tree.record(path.clone(), directory)? else {
            continue;
        };
        let mut left = size;
        while left != 0 {
            let limit = left.min(BUF as u64) as usize;
            let n = read.read(&mut scratch[..limit])?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            tree.bytes(n)?;
            tree.stats.account(n)?;
            file.write_all(&scratch[..n])?;
            left -= n as u64;
        }
        file.sync_data()?;
        if let Some(Entry::File { complete, .. }) = tree.items.get_mut(&path) {
            *complete = true;
        }
    }
}

fn open_directory(path: &Path, create: bool) -> io::Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(rejected());
    }
    let mut fd = posix::open("/", DIR, Mode::empty())?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(part) => {
                if create {
                    match posix::mkdirat(&fd, part, PRIVATE_DIR) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                fd = posix::openat(&fd, part, DIR, Mode::empty())?;
            }
            _ => return Err(rejected()),
        }
    }
    Ok(fd)
}

fn private_dir(path: &Path) -> io::Result<OwnedFd> {
    let fd = open_directory(path, true)?;
    let stat = posix::fstat(&fd)?;
    if stat.st_uid != rustix::process::geteuid().as_raw() || stat.st_mode & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(fd)
}

fn make_dirs(parent: &OwnedFd, parts: &[String]) -> io::Result<OwnedFd> {
    let mut dir = rustix::io::dup(parent)?;
    for part in parts {
        match posix::mkdirat(&dir, part, PRIVATE_DIR) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        dir = posix::openat(&dir, part, DIR, Mode::empty())?;
    }
    Ok(dir)
}

fn private_file(dir: &OwnedFd, name: &str) -> io::Result<File> {
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
    Ok(File::from(posix::openat(dir, name, flags, PRIVATE_FILE)?))
}

fn read_file(dir: &OwnedFd, name: &str) -> io::Result<File> {
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY | OFlags::NONBLOCK;
    let file = File::from(posix::openat(dir, name, flags, Mode::empty())?);
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(rejected())
    }
}

fn same(mut a: File, mut b: File) -> io::Result<bool> {
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let mut lhs = [0; BUF];
    let mut rhs = [0; BUF];
    loop {
        let left = read_prefix(&mut a, &mut lhs)?;
        let right = read_prefix(&mut b, &mut rhs)?;
        if left != right || lhs[..left] != rhs[..right] {
            return Ok(false);
        }
        if left == 0 {
            return Ok(true);
        }
    }
}

struct CopyIn<'a> {
    out: &'a OwnedFd,
    name: String,
}

impl Drop for CopyIn<'_> {
    fn drop(&mut self) {
        let _ = posix::unlinkat(self.out, &self.name, AtFlags::empty());
    }
}

fn local_copy<'a>(source: &OwnedFd, slot: &str, out: &'a OwnedFd) -> io::Result<CopyIn<'a>> {
    let mut unique = [0u8; 16];
    getrandom::fill(&mut unique).map_err(|_| io::ErrorKind::Other)?;
    let name = format!(".mochi-receive-{:032x}", u128::from_ne_bytes(unique));
    let mut file = private_file(out, &name)?;
    let staged = CopyIn { out, name };
    let stats = Space {
        dir: out,
        used: Cell::new(0),
        next_check: Cell::new(0),
    };
    let mut input = read_file(source, slot)?;
    let mut bytes = [0; BUF];
    loop {
        let n = input.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        stats.account(n)?;
        file.write_all(&bytes[..n])?;
    }
    file.sync_all()?;
    Ok(staged)
}

fn candidate(base: &str, index: usize) -> String {
    if index == 0 {
        return base.into();
    }
    let path = Path::new(base);
    let stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(base);
    let ext = path
        .extension()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let suffix = if ext.is_empty() {
        format!("-{index}")
    } else {
        format!("-{index}.{ext}")
    };
    let mut stem_end = stem.len().min(255usize.saturating_sub(suffix.len()));
    while !stem.is_char_boundary(stem_end) {
        stem_end -= 1;
    }
    // A pathological, maximal extension can't consume the collision suffix.
    if suffix.len() > 254 {
        format!("AirDrop-{index}")
    } else {
        format!("{}{suffix}", &stem[..stem_end])
    }
}

fn put(
    source: &OwnedFd,
    slot: &str,
    out: &OwnedFd,
    name: &str,
    deduplicate: bool,
) -> io::Result<String> {
    let mut staged: Option<CopyIn<'_>> = None;
    for index in 0..10_000 {
        let target = candidate(name, index);
        let result = match staged.as_ref() {
            Some(local) => posix::linkat(out, &local.name, out, &target, AtFlags::empty()),
            None => posix::linkat(source, slot, out, &target, AtFlags::empty()),
        };
        let result = if result == Err(Errno::XDEV) && staged.is_none() {
            let local = local_copy(source, slot, out)?;
            let result = posix::linkat(out, &local.name, out, &target, AtFlags::empty());
            staged = Some(local);
            result
        } else {
            result
        };
        match result {
            Ok(()) => {
                posix::fsync(out)?;
                return Ok(target);
            }
            Err(Errno::EXIST) => {
                if deduplicate
                    && read_file(out, &target)
                        .ok()
                        .zip(read_file(source, slot).ok())
                        .is_some_and(|(a, b)| same(a, b).unwrap_or(false))
                {
                    return Ok(target);
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use flate2::{
        write::{GzEncoder, ZlibEncoder},
        Compression,
    };
    use std::{fs, os::unix::fs::symlink};

    pub(crate) fn record(name: &str, mode: u32, declared: usize, payload: &[u8]) -> Vec<u8> {
        let mut buffer = format!(
            "070707000000000001{mode:06o}00000000000000000100000000000000000{:06o}{declared:011o}",
            name.len() + 1
        )
        .into_bytes();
        assert_eq!(buffer.len(), HEADER);
        buffer.extend(name.as_bytes());
        buffer.push(0);
        buffer.extend_from_slice(payload);
        buffer
    }

    pub(crate) fn trailer() -> Vec<u8> {
        record("TRAILER!!!", 0, 0, &[])
    }

    fn stored(bytes: &[u8]) -> Vec<u8> {
        let mut frame = (0x80000000 | bytes.len() as u32).to_be_bytes().to_vec();
        frame.extend(bytes);
        frame
    }

    fn compressed(bytes: &[u8]) -> Vec<u8> {
        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::default());
        zlib.write_all(bytes).unwrap();
        let zipped = zlib.finish().unwrap();
        let mut frame = (zipped.len() as u32).to_be_bytes().to_vec();
        frame.extend(zipped);
        frame
    }

    pub(crate) struct Sandbox {
        _dir: tempfile::TempDir,
        pub(crate) work: PathBuf,
        pub(crate) recovery: PathBuf,
        pub(crate) output: PathBuf,
    }

    impl Sandbox {
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let output = dir.path().join("downloads");
            fs::create_dir(&output).unwrap();
            Self {
                work: dir.path().join("incoming"),
                recovery: dir.path().join("recovery"),
                output,
                _dir: dir,
            }
        }

        fn receive(&self, bytes: impl Read, format: Format) -> Received {
            receive(
                bytes,
                format,
                &self.work,
                &self.output,
                &self.recovery,
                |_| true,
            )
            .unwrap()
        }
    }

    #[test]
    fn compressed_and_stored_dvzip_frames_reassemble_exact_records_and_unwrap_ios_paths() {
        let box_ = Sandbox::new();
        let photo = b"photo contents including TRAILER!!!\0 exactly";
        let data = [
            record(".", 0o040755, 0, &[]),
            record(
                "./NSIRD_AirDrop_A/Pictures/photo.jpg",
                0o100644,
                photo.len(),
                photo,
            ),
            record(
                "./NSIRD_AirDrop_A/Pictures/photo.AAE",
                0o100644,
                5,
                b"edits",
            ),
            record("./NSIRD_AirDrop_A/Pictures/Empty", 0o040750, 0, &[]),
            trailer(),
        ]
        .concat();
        let wire = [
            compressed(&data[..69]),
            stored(&data[69..215]),
            compressed(&data[215..]),
            vec![0; 4],
        ]
        .concat();
        let received = box_.receive(wire.as_slice(), Format::DvZip);
        assert_eq!(received.integrity, Integrity::Complete);
        assert_eq!(
            received.published,
            [
                PathBuf::from("Pictures/Empty"),
                PathBuf::from("Pictures/photo.jpg")
            ]
        );
        assert_eq!(received.wire_bytes, wire.len() as u64);
        assert_eq!(received.decoded_bytes, data.len() as u64);
        assert_eq!(
            fs::read(box_.output.join("Pictures/photo.jpg")).unwrap(),
            photo
        );
        assert!(!box_.output.join("Pictures/photo.AAE").exists());
        let recovery = received.recovery.unwrap();
        assert_eq!(
            fs::read(recovery.join("files/NSIRD_AirDrop_A/Pictures/photo.AAE")).unwrap(),
            b"edits"
        );
    }

    #[test]
    fn an_interrupted_stored_frame_only_publishes_whole_files_and_keeps_true_partial_bytes() {
        let box_ = Sandbox::new();
        let first = record("ready.txt", 0o100644, 6, b"ready!");
        let cut = record("clip.mp4", 0o100644, 500, b"only these bytes");
        let wire = [
            stored(&first),
            (0x80000000 | 1000u32).to_be_bytes().to_vec(),
            cut,
        ]
        .concat();
        let result = box_.receive(wire.as_slice(), Format::DvZip);
        assert_eq!(result.integrity, Integrity::Interrupted);
        assert_eq!(result.published, [PathBuf::from("ready.txt")]);
        assert!(!box_.output.join("clip.mp4").exists());
        let recover = result.recovery.unwrap();
        assert_eq!(
            fs::read(recover.join("partials/clip.mp4")).unwrap(),
            b"only these bytes"
        );
        assert_eq!(fs::read(recover.join("upload.dvzip")).unwrap(), wire);
    }

    #[test]
    fn bad_trailer_data_unsafe_names_and_special_types_stay_out_of_downloads() {
        let ok = record("ok.txt", 0o100644, 2, b"ok");
        for invalid in [
            record("../not-a-member", 0o100644, 0, b""),
            record("/not-a-member", 0o100644, 0, b""),
            record("link", 0o120777, 0, b""),
            record("ok.txt", 0o100644, 0, b""),
            record("ok.txt/child", 0o100644, 0, b""),
        ] {
            let box_ = Sandbox::new();
            let bytes = [ok.clone(), invalid, trailer()].concat();
            let result = box_.receive(bytes.as_slice(), Format::Cpio);
            assert_eq!(result.integrity, Integrity::Rejected);
            assert!(result.published.is_empty());
            assert!(!box_.output.join("ok.txt").exists());
            assert_eq!(
                fs::read(result.recovery.unwrap().join("upload.cpio")).unwrap(),
                bytes
            );
        }
        let box_ = Sandbox::new();
        let bytes = [stored(&[ok, trailer()].concat()), vec![0; 5]].concat();
        assert_eq!(
            box_.receive(bytes.as_slice(), Format::DvZip).integrity,
            Integrity::Rejected
        );
    }

    #[test]
    fn never_overwrites_or_follows_an_existing_target_and_deduplicates_identical_files() {
        let box_ = Sandbox::new();
        let sentinel = box_._dir.path().join("sentinel.txt");
        fs::write(&sentinel, b"user content").unwrap();
        symlink(&sentinel, box_.output.join("image.png")).unwrap();
        fs::write(box_.output.join("image-1.png"), b"old image").unwrap();
        let wire = [record("image.png", 0o100644, 3, b"new"), trailer()].concat();
        for _ in 0..2 {
            let result = box_.receive(wire.as_slice(), Format::Cpio);
            assert_eq!(result.integrity, Integrity::Complete);
            assert_eq!(result.published, [PathBuf::from("image-2.png")]);
        }
        assert_eq!(fs::read(&sentinel).unwrap(), b"user content");
        assert_eq!(
            fs::read(box_.output.join("image-1.png")).unwrap(),
            b"old image"
        );
        assert_eq!(fs::read(box_.output.join("image-2.png")).unwrap(), b"new");
        assert!(!box_.output.join("image-3.png").exists());
        let outside = box_._dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, box_.output.join("Folder")).unwrap();
        let body = [record("Folder/hidden.txt", 0o100644, 2, b"no"), trailer()].concat();
        let result = box_.receive(body.as_slice(), Format::Cpio);
        assert_eq!(result.integrity, Integrity::Interrupted);
        assert!(!outside.join("hidden.txt").exists());
        assert_eq!(
            fs::read(result.recovery.unwrap().join("files/Folder/hidden.txt")).unwrap(),
            b"no"
        );
    }

    #[test]
    fn gzip_checksum_and_final_eof_are_required_even_when_its_header_is_split() {
        struct Split<'a>(&'a [u8]);
        impl Read for Split<'_> {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                let len = dst.len().min(1);
                self.0.read(&mut dst[..len])
            }
        }
        let archive = [record("test.txt", 0o100644, 4, b"data"), trailer()].concat();
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(&archive).unwrap();
        let wire = gzip.finish().unwrap();
        let box_ = Sandbox::new();
        let result = box_.receive(Split(&wire), Format::Cpio);
        assert_eq!(result.integrity, Integrity::Complete);
        for suffix in [
            wire[..wire.len() - 1].to_vec(),
            [wire.clone(), vec![1, 2]].concat(),
        ] {
            let box_ = Sandbox::new();
            assert_eq!(
                box_.receive(Split(&suffix), Format::Cpio).integrity,
                Integrity::Rejected
            );
            assert!(!box_.output.join("test.txt").exists());
        }
    }

    #[test]
    fn a_failed_recovery_move_keeps_the_raw_payload_and_partial_in_the_private_cache() {
        let box_ = Sandbox::new();
        fs::write(&box_.recovery, b"user's existing path").unwrap();
        let wire = record("partial.mov", 0o100644, 300, b"actual");
        let result = box_.receive(wire.as_slice(), Format::Cpio);
        assert_eq!(result.integrity, Integrity::Interrupted);
        let preserved = result.recovery.unwrap();
        assert!(preserved.starts_with(&box_.work));
        assert_eq!(fs::read(preserved.join("upload.cpio")).unwrap(), wire);
        assert_eq!(fs::read(preserved.join("1")).unwrap(), b"actual");
        assert!(preserved.join("recovery.json").is_file());
        assert_eq!(fs::read(&box_.recovery).unwrap(), b"user's existing path");
    }
}
