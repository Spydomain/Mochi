//! Prepare only the selected files, using the same odc CPIO and 128 KiB
//! zlib-wrapped DVZip blocks as the existing sender. No directory walks,
//! process invocation, or whole-transfer allocation.
#![forbid(unsafe_code)]

use std::{
    collections::HashSet,
    fs::Metadata,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

use flate2::{write::ZlibEncoder, Compression};
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};

const MAX_FIELDS: u64 = (1 << 33) - 1;
const BLOCK: usize = 128 * 1024;
const MAX_FILES: usize = 100;
const SPACE_CHECK: u64 = 8 * 1024 * 1024;
const MIN_FREE: u64 = 256 * 1024 * 1024;

pub(crate) struct Selected {
    pub(crate) name: String,
    pub(crate) uti: &'static str,
    pub(crate) archive_path: String,
    file: File,
    metadata: Metadata,
}

impl Selected {
    pub(crate) async fn open(files: &[String]) -> io::Result<Vec<Self>> {
        if files.is_empty() || files.len() > MAX_FILES {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut entries = Vec::with_capacity(files.len());
        let mut names = HashSet::new();
        for path in files {
            let path = Path::new(path);
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(io::ErrorKind::InvalidInput)?;
            if !path.is_absolute()
                || filename.len() > 255
                || filename.contains('\\')
                || filename.chars().any(char::is_control)
                || !names.insert(filename.to_lowercase())
            {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .await?;
            let metadata = file.metadata().await?;
            if !metadata.is_file() || metadata.len() > MAX_FIELDS {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let mut prefix = [0; 128];
            let count = metadata.len().min(prefix.len() as u64) as usize;
            file.read_exact(&mut prefix[..count]).await?;
            file.rewind().await?;
            entries.push(Self {
                name: filename.to_owned(),
                archive_path: format!("./{filename}"),
                uti: file_type(filename, &prefix[..count]),
                file,
                metadata,
            });
        }
        Ok(entries)
    }
}

pub(crate) struct Payload {
    pub(crate) file: File,
    pub(crate) len: u64,
}

impl Payload {
    pub(crate) async fn build(mut selected: Vec<Selected>) -> io::Result<Self> {
        let file = spool()?;
        let mut stream = DvZip {
            stats: file.try_clone()?,
            out: File::from_std(file),
            block: Vec::with_capacity(BLOCK),
            size: 0,
            next_space_check: 0,
        };
        let mut scratch = vec![0; BLOCK];
        for (index, item) in selected.iter_mut().enumerate() {
            let old = &item.metadata;
            if !unchanged(old, &item.file.metadata().await?) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let info = Header {
                ino: index as u64 + 1,
                mode: 0o100000 | (old.mode() & 0o777),
                mtime: old.mtime().clamp(0, MAX_FIELDS as i64) as u64,
                size: old.len(),
            };
            stream.extend(&info.bytes(&item.archive_path)).await?;
            let mut remaining = info.size;
            while remaining > 0 {
                let count = remaining.min(BLOCK as u64) as usize;
                item.file.read_exact(&mut scratch[..count]).await?;
                stream.extend(&scratch[..count]).await?;
                remaining -= count as u64;
            }
            if !unchanged(old, &item.file.metadata().await?) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        stream
            .extend(&Header::default().bytes("TRAILER!!!"))
            .await?;
        if !stream.block.is_empty() {
            stream.flush_block().await?;
        }
        stream.out.flush().await?;
        stream.out.rewind().await?;
        Ok(Self {
            file: stream.out,
            len: stream.size,
        })
    }
}

#[cfg(not(test))]
fn spool() -> io::Result<std::fs::File> {
    use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt, path::PathBuf};
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .ok_or(io::ErrorKind::NotFound)?;
    let dir = cache.join("mochi/airdrop/outgoing");
    DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    tempfile::tempfile_in(dir)
}

#[cfg(test)]
fn spool() -> io::Result<std::fs::File> {
    tempfile::tempfile()
}

fn unchanged(original: &Metadata, now: &Metadata) -> bool {
    original.len() == now.len()
        && original.mtime() == now.mtime()
        && original.mtime_nsec() == now.mtime_nsec()
        && original.ctime() == now.ctime()
        && original.ctime_nsec() == now.ctime_nsec()
}

#[derive(Default)]
struct Header {
    ino: u64,
    mode: u32,
    mtime: u64,
    size: u64,
}

impl Header {
    fn bytes(&self, path: &str) -> Vec<u8> {
        // Zero uid/gid/dev instead of leaking local account information.
        // ODC has no alignment padding; names include the trailing NUL.
        let Header {
            ino,
            mode,
            mtime,
            size,
        } = self;
        let mut bytes = format!(
            "070707000000{ino:06o}{mode:06o}000000000000000001000000{mtime:011o}{:06o}{size:011o}",
            path.len() + 1
        )
        .into_bytes();
        debug_assert_eq!(bytes.len(), 76);
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(0);
        bytes
    }
}

struct DvZip {
    stats: std::fs::File,
    out: File,
    block: Vec<u8>,
    size: u64,
    next_space_check: u64,
}

impl DvZip {
    async fn extend(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let count = (BLOCK - self.block.len()).min(bytes.len());
            self.block.extend_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
            if self.block.len() == BLOCK {
                self.flush_block().await?;
            }
        }
        Ok(())
    }

    async fn flush_block(&mut self) -> io::Result<()> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&self.block)?;
        let encoded = encoder.finish()?;
        let len = u32::try_from(encoded.len()).map_err(|_| io::ErrorKind::InvalidData)?;
        if self.size + u64::from(len) + 4 >= self.next_space_check {
            let stats = rustix::fs::fstatvfs(&self.stats)?;
            let free = stats.f_bavail.saturating_mul(stats.f_frsize);
            if free < MIN_FREE + SPACE_CHECK {
                return Err(io::ErrorKind::StorageFull.into());
            }
            self.next_space_check = self.size + SPACE_CHECK;
        }
        self.out.write_all(&len.to_be_bytes()).await?;
        self.out.write_all(&encoded).await?;
        self.block.clear();
        self.size += 4 + u64::from(len);
        Ok(())
    }
}

fn file_type(filename: &str, prefix: &[u8]) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match prefix {
        [0xff, 0xd8, 0xff, ..] => "public.jpeg",
        [0x89, b'P', b'N', b'G', 13, 10, 26, 10, ..] => "public.png",
        [b'G', b'I', b'F', b'8', ..] => "com.compuserve.gif",
        [b'I', b'I', 42, 0, ..] | [b'M', b'M', 0, 42, ..] => "public.tiff",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "org.webmproject.webp",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => {
            "com.microsoft.waveform-audio"
        }
        [b'R', b'I', b'F', b'F', _, _, _, _, b'A', b'V', b'I', b' ', ..] => "public.video",
        [0x1f, 0x8b, ..] => "org.gnu.gnu-zip-archive",
        [b'P', b'K', 3, 4, ..] | [b'P', b'K', 5, 6, ..] => match ext.as_str() {
            "docx" => "org.openxmlformats.wordprocessingml.document",
            "xlsx" => "org.openxmlformats.spreadsheetml.sheet",
            "pptx" => "org.openxmlformats.presentationml.presentation",
            _ => "public.zip-archive",
        },
        [_, _, _, _, b'f', b't', b'y', b'p', b'h', b'e', b'i', b'c', ..]
        | [_, _, _, _, b'f', b't', b'y', b'p', b'h', b'e', b'i', b'x', ..] => "public.heic",
        [_, _, _, _, b'f', b't', b'y', b'p', b'm', b'i', b'f', b'1', ..] => "public.heif",
        [_, _, _, _, b'f', b't', b'y', b'p', b'q', b't', b' ', b' ', ..] => {
            "com.apple.quicktime-movie"
        }
        [_, _, _, _, b'f', b't', b'y', b'p', b'M', b'4', b'A', b' ', ..] => "public.mpeg-4-audio",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => match ext.as_str() {
            "heic" => "public.heic",
            "heif" => "public.heif",
            "m4a" => "public.mpeg-4-audio",
            "avif" => "public.image",
            _ => "public.mpeg-4",
        },
        [b'I', b'D', b'3', ..] => "public.mp3",
        _ if prefix.windows(5).any(|bytes| bytes == b"%PDF-") => "com.adobe.pdf",
        _ => match ext.as_str() {
            "txt" | "log" | "md" => "public.plain-text",
            "csv" => "public.comma-separated-values-text",
            "html" | "htm" => "public.html",
            "json" => "public.json",
            "rtf" => "public.rtf",
            "pdf" => "com.adobe.pdf",
            "doc" => "com.microsoft.word.doc",
            "xls" => "com.microsoft.excel.xls",
            "ppt" => "com.microsoft.powerpoint.ppt",
            "docx" => "org.openxmlformats.wordprocessingml.document",
            "xlsx" => "org.openxmlformats.spreadsheetml.sheet",
            "pptx" => "org.openxmlformats.presentationml.presentation",
            "jpeg" | "jpg" => "public.jpeg",
            "heic" => "public.heic",
            "heif" => "public.heif",
            "png" => "public.png",
            "gif" => "com.compuserve.gif",
            "tif" | "tiff" => "public.tiff",
            "webp" => "org.webmproject.webp",
            "avif" | "bmp" | "svg" => "public.image",
            "dng" | "arw" | "cr2" | "cr3" | "nef" => "public.camera-raw-image",
            "mp4" | "m4v" => "public.mpeg-4",
            "mov" => "com.apple.quicktime-movie",
            "avi" | "mkv" | "webm" => "public.video",
            "mp3" => "public.mp3",
            "aac" | "m4a" => "public.mpeg-4-audio",
            "wav" | "flac" | "ogg" => "public.audio",
            "zip" => "public.zip-archive",
            "gz" => "org.gnu.gnu-zip-archive",
            _ => "public.data",
        },
    }
}

#[cfg(test)]
pub(crate) fn unpack_for_test(payload: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut input = payload;
    let mut decoded = Vec::new();
    let mut blocks = 0;
    while !input.is_empty() {
        let len = u32::from_be_bytes(input[..4].try_into().unwrap()) as usize;
        let before = decoded.len();
        let end = 4 + len;
        flate2::read::ZlibDecoder::new(&input[4..end])
            .read_to_end(&mut decoded)
            .unwrap();
        if end < input.len() {
            assert_eq!(decoded.len() - before, BLOCK);
        } else {
            assert!((1..=BLOCK).contains(&(decoded.len() - before)));
        }
        blocks += 1;
        input = &input[end..];
    }
    assert_ne!(blocks, 0);
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn read_entries(mut archive: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        while !archive.is_empty() {
            assert_eq!(&archive[..6], b"070707");
            let octal =
                |bytes| usize::from_str_radix(std::str::from_utf8(bytes).unwrap(), 8).unwrap();
            let len = octal(&archive[59..65]);
            let size = octal(&archive[65..76]);
            assert_eq!(archive[76 + len - 1], 0);
            let name = std::str::from_utf8(&archive[76..76 + len - 1]).unwrap();
            if name == "TRAILER!!!" {
                assert_eq!(size, 0);
                assert_eq!(archive.len(), 76 + len);
                return files;
            }
            files.push((name.into(), archive[76 + len..76 + len + size].to_vec()));
            archive = &archive[76 + len + size..];
        }
        panic!("missing odc trailer");
    }

    #[tokio::test]
    async fn mixed_selection_preserves_names_and_all_bytes_across_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("city photo.dat");
        let pdf = dir.path().join("notes.pdf");
        let empty = dir.path().join("empty");
        let mut bytes: Vec<_> = (0..BLOCK * 3 + 25).map(|i| (i % 211) as u8).collect();
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        fs::write(&png, &bytes).unwrap();
        fs::write(&pdf, b"%PDF-1.0\n").unwrap();
        fs::write(&empty, []).unwrap();
        let files = [png, pdf, empty].map(|path| path.to_str().unwrap().to_owned());
        let selected = Selected::open(&files).await.unwrap();
        assert_eq!(
            selected.iter().map(|file| file.uti).collect::<Vec<_>>(),
            ["public.png", "com.adobe.pdf", "public.data"]
        );
        let mut payload = Payload::build(selected).await.unwrap();
        let mut encoded = Vec::new();
        payload.file.read_to_end(&mut encoded).await.unwrap();
        assert_eq!(payload.len, encoded.len() as u64);
        assert_eq!(
            read_entries(&unpack_for_test(&encoded)),
            [
                ("./city photo.dat".into(), bytes),
                ("./notes.pdf".into(), b"%PDF-1.0\n".to_vec()),
                ("./empty".into(), vec![]),
            ]
        );
    }

    #[tokio::test]
    async fn archive_never_opens_a_symlink_or_sends_a_file_modified_after_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        let link = dir.path().join("link.txt");
        fs::write(&path, b"one").unwrap();
        symlink(&path, &link).unwrap();
        assert!(Selected::open(&[link.to_str().unwrap().into()])
            .await
            .is_err());
        let opened = Selected::open(&[path.to_str().unwrap().into()])
            .await
            .unwrap();
        fs::write(&path, b"changed file").unwrap();
        assert!(Payload::build(opened).await.is_err());
    }

    #[tokio::test]
    #[ignore = "uses bsdtar to validate the DVZip-decoded CPIO independently"]
    async fn cpio_is_readable_by_libarchive_without_rewriting_the_basename() {
        use std::process::{Command, Stdio};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hello world.txt");
        fs::write(&file, b"one two three").unwrap();
        let mut payload = Payload::build(
            Selected::open(&[file.to_str().unwrap().into()])
                .await
                .unwrap(),
        )
        .await
        .unwrap();
        let mut bytes = Vec::new();
        payload.file.read_to_end(&mut bytes).await.unwrap();
        let mut bsdtar = Command::new("bsdtar")
            .args(["-xOf", "-", "./hello world.txt"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        bsdtar
            .stdin
            .take()
            .unwrap()
            .write_all(&unpack_for_test(&bytes))
            .unwrap();
        let result = bsdtar.wait_with_output().unwrap();
        assert!(result.status.success(), "{:?}", result.stderr);
        assert_eq!(result.stdout, b"one two three");
    }
}
