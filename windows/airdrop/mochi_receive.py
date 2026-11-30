"""Private, bounded-memory AirDrop workspaces and verified-file publishing."""
import errno
import filecmp
import hashlib
import io
import json
import mmap
import os
from pathlib import Path, PurePosixPath
import plistlib
import shutil
import struct
import tempfile
import threading
import time
import zlib


class RequestBodyTooLarge(ValueError):
    pass


CONTROL_BODY_LIMIT = 1024 * 1024


class UploadPermissions:
    """One expiring, single-use file upload grant per accepted peer address.

    TCP source ports change between Ask and Upload. Include the IPv6 scope,
    but not the source port. This binds consent to the network peer, not to a
    claimed sender name (and does not authenticate devices sharing an address).
    State belongs to one HTTP server and never survives a receiver restart.
    """
    TTL = 120
    MAX_PEERS = 64

    def __init__(self, clock=time.monotonic):
        self.clock = clock
        self.lock = threading.Lock()
        self.entries = {}
        self.upload_active = False

    @staticmethod
    def peer(address):
        return (address[0], address[3] if len(address) > 3 else 0)

    @staticmethod
    def fingerprint(request):
        transfer = request.get('TransferID')
        files = request.get('Files')
        if not isinstance(transfer, str) or not 1 <= len(transfer) <= 128 or not files:
            return None
        # Bind retries to the full manifest and conversion choices, not just a
        # claimed ID. No sender names, file names or identities are logged.
        manifest = {key: request[key] for key in
                    ('TransferID', 'Files', 'Items', 'ConvertMediaFormats') if key in request}
        try:
            return hashlib.sha256(plistlib.dumps(manifest, fmt=plistlib.FMT_BINARY)).digest()
        except (TypeError, ValueError, OverflowError):
            return None

    def begin(self, address, fingerprint=None):
        peer = self.peer(address)
        with self.lock:
            # There is one receive-progress slot in the island. A new Ask
            # must not run its hook and replace that slot during an upload.
            if self.upload_active:
                return None
            now = self.clock()
            self.entries = {p: entry for p, entry in self.entries.items() if entry[2] > now}
            # The shell hook rejects overlapping prompts with flock. Preserve
            # the first pending ticket so that refusal cannot invalidate the
            # explicit decision the user is still making for that request.
            if peer in self.entries and not self.entries[peer][1]:
                return None
            if (fingerprint is not None and peer in self.entries
                    and self.entries[peer][3] == fingerprint):
                return self.entries[peer][0]
            if peer not in self.entries and len(self.entries) >= self.MAX_PEERS:
                return None
            ticket = object()
            self.entries[peer] = (ticket, False, now + self.TTL, fingerprint)
            return ticket

    def accepted(self, address, ticket):
        with self.lock:
            entry = self.entries.get(self.peer(address))
            return bool(entry and entry[0] is ticket and entry[1] and entry[2] > self.clock())

    def accept(self, address, ticket):
        peer = self.peer(address)
        with self.lock:
            entry = self.entries.get(peer)
            now = self.clock()
            if entry is None or entry[0] is not ticket or entry[2] <= now:
                return False
            # A retry may reuse consent but may never keep extending its life.
            if not entry[1]:
                self.entries[peer] = (ticket, True, now + self.TTL, entry[3])
            return True

    def cancel(self, address, ticket):
        peer = self.peer(address)
        with self.lock:
            entry = self.entries.get(peer)
            if entry is not None and entry[0] is ticket:
                del self.entries[peer]

    def revoke_accepted(self, address):
        with self.lock:
            peer = self.peer(address)
            entry = self.entries.get(peer)
            if entry and entry[1]:
                del self.entries[peer]

    def consume(self, address):
        with self.lock:
            entry = self.entries.get(self.peer(address))
            if entry is None or not entry[1] or entry[2] <= self.clock():
                return False
            del self.entries[self.peer(address)]
            return True

    def start_upload(self, address):
        with self.lock:
            peer = self.peer(address)
            entry = self.entries.get(peer)
            if self.upload_active or entry is None or not entry[1] or entry[2] <= self.clock():
                return False
            del self.entries[peer]
            self.upload_active = True
            return True

    def finish_upload(self):
        with self.lock:
            self.upload_active = False


def read_control_body(rfile, headers, limit=CONTROL_BODY_LIMIT):
    """Bound both announced and cumulative bytes before parsing a plist."""
    encoding = headers.get("Transfer-Encoding", headers.get("transfer-encoding", "")).lower()
    length = headers.get("Content-Length", headers.get("content-length"))
    if encoding:
        if encoding != "chunked" or length is not None:
            raise ValueError("ambiguous or unsupported request framing")
        stream = HTTPChunkedReader(rfile, max_bytes=limit)
        remaining = None
    else:
        word = "0" if length is None else length
        if not word or not word.isascii() or not word.isdecimal():
            raise ValueError("invalid Content-Length")
        # Avoid converting an attacker-sized integer before the bound check.
        word = word.lstrip("0") or "0"
        if len(word) > len(str(limit)) or int(word) > limit:
            raise RequestBodyTooLarge("request body exceeds limit")
        remaining = int(word)
        stream = rfile
    body = bytearray()
    while remaining is None or remaining:
        block = stream.read(min(65536, remaining) if remaining is not None else 65536)
        if not block:
            if remaining:
                raise ValueError("truncated request body")
            break
        body.extend(block)
        if remaining is not None:
            remaining -= len(block)
    return bytes(body)


class HTTPChunkedReader(io.RawIOBase):
    """Read chunk bodies incrementally, including chunk extensions/trailers."""
    def __init__(self, rfile, max_bytes=None):
        self.rfile = rfile
        self.max_bytes = max_bytes
        self.remaining = 0
        self.separator = False
        self.finished = False
        self.total = 0

    def _line(self):
        line = self.rfile.readline(8193)
        if not line or len(line) > 8192 or not line.endswith(b"\r\n"):
            raise ValueError("truncated or oversized HTTP chunk header")
        return line

    def readinto(self, buf):
        if not buf or self.finished:
            return 0
        if not self.remaining:
            if self.separator and self._line() != b"\r\n":
                raise ValueError("invalid HTTP chunk separator")
            word = self._line().split(b";", 1)[0].strip()
            if not word or any(c not in b"0123456789abcdefABCDEF" for c in word):
                raise ValueError("invalid HTTP chunk length")
            self.remaining = int(word, 16)
            if self.max_bytes is not None and self.total + self.remaining > self.max_bytes:
                raise RequestBodyTooLarge("request body exceeds limit")
            if not self.remaining:
                for _ in range(128):
                    if self._line() == b"\r\n":
                        self.finished = True
                        return 0
                raise ValueError("too many HTTP trailers")
        read = getattr(self.rfile, "read1", self.rfile.read)
        block = read(min(len(buf), self.remaining))
        if not block:
            raise ValueError("truncated HTTP chunk body")
        buf[:len(block)] = block
        self.remaining -= len(block)
        self.total += len(block)
        self.separator = True
        return len(block)


def finish_http_upload(reader, raw, storage, connection):
    """Consume the HTTP ending before replying after a verified DVZip trailer.

    Only an optional four-byte DVZip terminator may follow the archive. Bound
    both extra payload and individual reads; a lost HTTP ending must not turn
    into the full upload inactivity wait. Do not acknowledge while the sender
    is still writing normal ending bytes: closing with unread input can reset
    its connection even though all user files arrived intact.
    """
    previous = connection.gettimeout()
    try:
        connection.settimeout(15)
        remaining = max(0, 5 - len(storage.detector.tail))
        while remaining:
            block = reader.read(remaining)
            if not block:
                return reader.finished
            raw.write(block)
            storage.observe(block)
            remaining -= len(block)
        return False  # More than four trailing bytes: full validation rejects it.
    except (TimeoutError, ValueError):
        return False  # Whole-file salvage still requires normal archive validation.
    finally:
        connection.settimeout(previous)


class DVZipEnd:
    """Recognize the ODC trailer at record boundaries, never inside file data."""
    LIMIT = 16 * 1024 * 1024

    def __init__(self, sink=None):
        self.wire = bytearray()
        self.record = bytearray()
        self.need = 76
        self.stage = "header"
        self.remaining = 0
        self.invalid = False
        self.finished = False
        self.sink = sink
        self.decoded_bytes = 0
        self.tail = b""

    def feed(self, data):
        if self.finished:
            self.tail = (self.tail + bytes(data))[:5]
            return True
        if self.invalid:
            return self.finished
        self.wire.extend(data)
        try:
            while len(self.wire) >= 4:
                word = struct.unpack_from(">I", self.wire)[0]
                size = word & 0x7fffffff
                if size > self.LIMIT or size == 0:
                    raise ValueError("invalid dvzip block length")
                if len(self.wire) < size + 4:
                    break
                payload = bytes(self.wire[4:4 + size])
                del self.wire[:4 + size]
                if word & 0x80000000:
                    decoded = payload
                else:
                    decoder = zlib.decompressobj()
                    decoded = decoder.decompress(payload, self.LIMIT + 1)
                    if (len(decoded) > self.LIMIT or not decoder.eof
                            or decoder.unused_data or decoder.unconsumed_tail):
                        raise ValueError("oversized or incomplete dvzip block")
                if self.sink is not None:
                    self.sink(decoded)
                self.decoded_bytes += len(decoded)
                self._odc(decoded)
                if self.finished:
                    self.tail = bytes(self.wire)
                    self.wire.clear()
                    return True
        except (ValueError, zlib.error, struct.error):
            self.invalid = True
            self.wire.clear()
        return False

    def _odc(self, data):
        offset = 0
        while offset < len(data) and not self.finished:
            if self.stage == "data":
                take = min(self.remaining, len(data) - offset)
                offset += take
                self.remaining -= take
                if self.remaining == 0:
                    self.stage, self.need = "header", 76
                continue
            take = min(self.need - len(self.record), len(data) - offset)
            self.record.extend(data[offset:offset + take])
            offset += take
            if len(self.record) < self.need:
                continue
            record = bytes(self.record)
            self.record.clear()
            if self.stage == "header":
                if record[:6] != b"070707":
                    raise ValueError("invalid ODC header")
                namesize = int(record[59:65], 8)
                self.remaining = int(record[65:76], 8)
                if not 1 <= namesize <= 65536 or self.remaining < 0:
                    raise ValueError("invalid ODC lengths")
                self.stage, self.need = "name", namesize
            else:
                if not record.endswith(b"\0"):
                    raise ValueError("unterminated ODC name")
                if record == b"TRAILER!!!\0" and self.remaining == 0:
                    self.finished = True
                elif self.remaining:
                    self.stage = "data"
                else:
                    self.stage, self.need = "header", 76


def safe_member(root, name):
    name = str(name).replace("\\", "/")
    parts = PurePosixPath(name)
    if parts.is_absolute() or ".." in parts.parts or "\0" in name:
        raise ValueError("unsafe archive member")
    path = root.joinpath(*parts.parts)
    if not path.is_relative_to(root) or path == root:
        raise ValueError("unsafe archive member")
    return path


def metadata(name):
    path = PurePosixPath(str(name).replace("\\", "/"))
    return (any(p == "__MACOSX" or p.startswith("._") for p in path.parts)
            or path.name in {".DS_Store", ".com.apple.containermanagerd.metadata.plist"}
            or path.suffix.lower() == ".aae")


def publish_file(source, destination):
    """Publish a whole file atomically, deduplicating without overwriting."""
    destination = Path(destination)
    base = source.name
    staged = None
    try:
        for number in range(100000):
            name = base if number == 0 else f"{source.stem}-{number}{source.suffix}"
            target = destination / name
            if target.exists() or target.is_symlink():
                if (not target.is_symlink() and target.is_file()
                        and target.stat().st_size == source.stat().st_size
                        and filecmp.cmp(source, target, shallow=False)):
                    return target
                continue
            try:
                os.link(source, target, follow_symlinks=False)
                return target
            except FileExistsError:
                continue
            except OSError as exc:
                if exc.errno != errno.EXDEV:
                    raise
                if staged is None:
                    fd, staged = tempfile.mkstemp(prefix=".mochi-receive-", dir=destination)
                    with os.fdopen(fd, "wb") as out, source.open("rb") as incoming:
                        shutil.copyfileobj(incoming, out, 1024 * 1024)
                        out.flush()
                        os.fsync(out.fileno())
                try:
                    os.link(staged, target, follow_symlinks=False)
                    return target
                except FileExistsError:
                    continue
        raise FileExistsError("too many files with the same name")
    finally:
        if staged is not None:
            os.unlink(staged)


def publication_parts(name, *, directory=False):
    """Return user directory components after the last transport wrapper."""
    parts = PurePosixPath(str(name).replace("\\", "/")).parts
    parts = parts if directory else parts[:-1]
    for index in range(len(parts) - 1, -1, -1):
        part = parts[index]
        if part.startswith(("PHMediaFormatConversionRequest-", "NSIRD_AirDrop_")) or part.endswith(".pvt"):
            return parts[index + 1:]
    return parts


def publication_directory(destination, name, *, directory=False):
    """Strip iOS transport wrappers, but preserve folders the user sent."""
    parent = destination
    for part in publication_parts(name, directory=directory):
        if part in ("..", "/"):
            raise ValueError("unsafe output directory")
        parent = parent / part
        if parent.is_symlink():
            raise ValueError("output directory is a symlink")
        parent.mkdir(mode=0o700, exist_ok=True)
    return parent


class ReceiveWorkspace:
    def __init__(self, destination, extension, total_bytes=None):
        self.destination = Path(destination).resolve()
        cache = Path(os.environ.get("XDG_CACHE_HOME", str(Path.home() / ".cache")))
        self.base = cache / "mochi" / "airdrop"
        incoming = self.base / "incoming"
        incoming.mkdir(parents=True, mode=0o700, exist_ok=True)
        os.chmod(self.base, 0o700)
        os.chmod(incoming, 0o700)
        self.directory = Path(tempfile.mkdtemp(prefix="receive-", dir=incoming))
        self.root = self.directory / "files"
        self.root.mkdir(mode=0o700)
        self.raw_path = self.directory / f"airdrop-received-{int(time.time())}.{extension}"
        self.decoded_path = self.directory / "decoded.cpio"
        self.mapping = None
        self.container_complete = False
        self._decoded_stream = None
        self._stream_error = False
        self.detector = DVZipEnd(self._write_decoded) if extension == "dvzip" else None
        self.wire_bytes = 0
        self._prefix = bytearray()
        self.started = time.monotonic()
        self._last_progress = float("-inf")
        self._progress_key = None
        self._progress_initial = True
        self.phase = "receiving"
        try:
            total = str(total_bytes or "")
            self.total_bytes = int(total) if total.isascii() and total.isdecimal() and len(total) <= 13 and 0 < int(total) <= 10**12 else None
        except (ValueError, TypeError):
            self.total_bytes = None
        self.directories = set()
        self.published = []
        self.verified_files = {}
        self._progress(force=True)

    def _progress(self, force=False):
        initial = self._progress_initial
        self._progress_initial = False
        if not initial and self._progress_key is None:
            return
        now = time.monotonic()
        if not force and now - self._last_progress < .2:
            return
        self._last_progress = now
        runtime = os.environ.get("XDG_RUNTIME_DIR")
        if not runtime:
            return
        marker = Path(runtime) / "mochi-airdrop" / "transfer.json"
        try:
            if marker.is_symlink() or marker.stat().st_uid != os.getuid():
                return
            data = json.loads(marker.read_text())
            if Path(data.get("directory", "")).resolve() != self.destination:
                return
            key = (data.get("start"), data.get("offset"))
            if initial:
                self._progress_key = key
            elif key != self._progress_key or data.get("rawPath") != str(self.raw_path):
                return  # Never overwrite a later accepted transfer's progress.
            data["rawPath"] = str(self.raw_path)
            elapsed = max(0, now - self.started)
            decoded = self.detector.decoded_bytes if self.detector is not None and not self.detector.invalid else None
            if self.detector is None and len(self._prefix) == 2 and self._prefix != b"\x1f\x8b":
                decoded = self.wire_bytes
            data["progress"] = {"phase": self.phase, "wireBytes": self.wire_bytes,
                "decodedBytes": decoded, "totalBytes": self.total_bytes,
                "elapsedMs": int(elapsed * 1000), "updatedMs": int(time.time() * 1000),
                "bytesPerSecond": self.wire_bytes / elapsed if elapsed > 0 else 0}
            fd, temporary = tempfile.mkstemp(prefix=".progress-", dir=marker.parent)
            try:
                with os.fdopen(fd, "w") as out:
                    json.dump(data, out)
                os.replace(temporary, marker)
            finally:
                if os.path.exists(temporary):
                    os.unlink(temporary)
        except (OSError, ValueError, TypeError):
            pass

    def observe(self, data):
        self.wire_bytes += len(data)
        self._prefix.extend(data[:max(0, 2 - len(self._prefix))])
        try:
            ended = self.detector is not None and self.detector.feed(data)
        except Exception:
            self._stream_error = True
            raise
        self._progress(force=bool(ended))
        return ended

    def set_phase(self, phase):
        if phase not in ("receiving", "verifying", "complete", "failed"):
            raise ValueError("invalid receive phase")
        self.phase = phase
        self._progress(force=True)

    def _write_decoded(self, data):
        if self._decoded_stream is None:
            self._decoded_stream = self.decoded_path.open("wb")
        self._decoded_stream.write(data)

    def _close_decoded(self):
        if self._decoded_stream is not None:
            self._decoded_stream.close()
            self._decoded_stream = None

    def decode_dvzip(self, path):
        # The CPIO verifier separately decides whether the archive has ended.
        # A missing container terminator is fine; a partial frame is not.
        self.container_complete = False
        streamed = self._decoded_stream is not None
        self._close_decoded()
        if (streamed and not self._stream_error and Path(path) == self.raw_path
                and self.detector.finished and not self.detector.invalid
                and self.detector.tail in (b"", b"\0" * 4)
                and Path(path).stat().st_size == self.wire_bytes):
            # Each full frame was already length/checksum validated while
            # receiving. Reuse that decoded stream, then run the SAME CPIO
            # member/extraction/publication checks. Never fast-path partial or
            # suspicious tails; the bounded salvage decoder below handles them.
            self.container_complete = True
            return self.map_cpio(self.decoded_path)
        intact = True
        frames = 0
        with open(path, "rb") as incoming, self.decoded_path.open("wb") as out:
            while header := incoming.read(4):
                if len(header) != 4:
                    intact = False
                    break
                word = struct.unpack(">I", header)[0]
                length = word & 0x7fffffff
                if length > DVZipEnd.LIMIT:
                    raise ValueError("oversized dvzip block")
                if not length:
                    intact = intact and word == 0 and not incoming.read(1)
                    break
                payload = incoming.read(length)
                frames += 1
                intact = intact and len(payload) == length
                if word & 0x80000000:
                    out.write(payload)
                else:
                    decoder = zlib.decompressobj()
                    decoded = decoder.decompress(payload, DVZipEnd.LIMIT + 1)
                    if len(decoded) > DVZipEnd.LIMIT or decoder.unconsumed_tail:
                        raise ValueError("oversized decoded block")
                    intact = intact and decoder.eof and not decoder.unused_data
                    out.write(decoded)
                if len(payload) != length:
                    break
        self.container_complete = bool(frames) and intact
        return self.map_cpio(self.decoded_path)

    def map_cpio(self, path):
        if self.mapping is not None:
            self.mapping.close()
        with open(path, "rb") as incoming:
            if os.fstat(incoming.fileno()).st_size == 0:
                return b""
            self.mapping = mmap.mmap(incoming.fileno(), 0, access=mmap.ACCESS_READ)
        return self.mapping

    def decode_gzip(self, path):
        self.container_complete = False
        decoder = zlib.decompressobj(16 + zlib.MAX_WBITS)
        with open(path, "rb") as incoming, self.decoded_path.open("wb") as out:
            while block := incoming.read(65536):
                while block:
                    decoded = decoder.decompress(block, 1024 * 1024)
                    out.write(decoded)
                    if decoder.eof:
                        # Feeding an ended decoder accumulates unused_data
                        # without bound. Reject tails before another call.
                        if decoder.unused_data or incoming.read(1):
                            raise ValueError("trailing data after gzip stream")
                        break
                    block = decoder.unconsumed_tail
                if decoder.eof:
                    break
        self.container_complete = decoder.eof
        return self.map_cpio(self.decoded_path), decoder.eof

    def extract_file(self, path):
        # Stream ODC directly: libarchive can pad or withhold an incomplete
        # member. Preserve exactly the bytes that arrived, never synthetic zeros.
        with open(path, "rb") as archive:
            while True:
                header = archive.read(76)
                if len(header) != 76 or header[:6] != b"070707":
                    raise ValueError("missing ODC header/trailer")
                mode = int(header[18:24], 8) & 0o170000
                namesize = int(header[59:65], 8)
                remaining = int(header[65:76], 8)
                if not 1 <= namesize <= 65536 or remaining < 0:
                    raise ValueError("invalid ODC member length")
                name = archive.read(namesize)
                if len(name) != namesize or not name.endswith(b"\0") or b"\0" in name[:-1]:
                    raise ValueError("invalid ODC name")
                name = name[:-1].decode("utf-8", "strict")
                if name == "TRAILER!!!" and remaining == 0:
                    return
                if mode == 0o040000 and name in (".", "./") and remaining == 0:
                    continue
                target = safe_member(self.root, name)
                if mode == 0o040000 and remaining == 0:
                    target.mkdir(parents=True, exist_ok=True)
                    self.directories.add(name)
                elif mode == 0o100000:
                    target.parent.mkdir(parents=True, exist_ok=True)
                    fd = os.open(target, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600)
                    with os.fdopen(fd, "wb") as out:
                        while remaining:
                            block = archive.read(min(remaining, 1024 * 1024))
                            if not block:
                                raise ValueError("truncated ODC file")
                            out.write(block)
                            remaining -= len(block)
                    self.verified_files[str(target.relative_to(self.root))] = self._file_identity(target)
                else:
                    raise ValueError("unsupported archive member type")

    @staticmethod
    def _file_identity(path):
        info = path.lstat()
        return (info.st_dev, info.st_ino, info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns)

    def verified_file(self, name):
        source = safe_member(self.root, name)
        identity = self.verified_files.get(str(source.relative_to(self.root)))
        return (identity is not None and not source.is_symlink() and source.is_file()
                and self._file_identity(source) == identity)

    def quarantine_partial(self, name):
        """Keep partials outside the archive namespace; never replace a member."""
        if self.verified_file(name):
            return
        source = safe_member(self.root, name)
        if not source.is_file() or source.is_symlink():
            return
        partial = safe_member(self.directory / "partials", name)
        partial.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
        # The private recovery tree can contain conflicting normalized names.
        # Use the same no-overwrite publication primitive as completed files.
        publish_file(source, partial.parent)
        # The enclosing `partials` namespace marks it as unfinished.
        source.unlink()

    @property
    def has_user_directories(self):
        """Allow the handler to accept a transfer containing only directories."""
        return next(self._empty_user_directories(), None) is not None

    def _empty_user_directories(self):
        for name in sorted(self.directories):
            source = safe_member(self.root, name)
            if (not metadata(name) and publication_parts(name, directory=True)
                    and not source.is_symlink() and source.is_dir()
                    and not any(source.iterdir())):
                yield name

    def _recovery_directory(self):
        state = Path(os.environ.get("XDG_STATE_HOME", str(Path.home() / ".local/state")))
        recovery = state / "mochi" / "airdrop" / "recovery"
        recovery.mkdir(parents=True, mode=0o700, exist_ok=True)
        os.chmod(recovery, 0o700)
        return recovery / self.directory.name

    def finish(self, complete, good):
        self._close_decoded()
        sidecars = []
        seen = set()
        for name in good:
            source = safe_member(self.root, name)
            if source in seen:
                continue
            seen.add(source)
            if not self.verified_file(name):
                raise ValueError("verified archive member changed before publication")
            if metadata(name):
                if (source.suffix.lower() == ".aae" and source.is_file()
                        and not source.is_symlink()):
                    sidecars.append(name)
                continue
            if source.is_file() and not source.is_symlink():
                target = publish_file(source, publication_directory(self.destination, name))
                self.published.append(str(target.relative_to(self.destination)))
        if complete:
            for name in self._empty_user_directories():
                target = publication_directory(self.destination, name, directory=True)
                self.published.append(str(target.relative_to(self.destination)))
        if self.mapping is not None:
            self.mapping.close()
            self.mapping = None
        if complete:
            if sidecars:
                recovery = self._recovery_directory()
                recovery.mkdir(mode=0o700)
                for name in sidecars:
                    target = safe_member(recovery / "files", name)
                    target.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
                    shutil.move(str(safe_member(self.root, name)), str(target))
            shutil.rmtree(self.directory)
            if sidecars:
                self.directory = recovery
        else:
            target = self._recovery_directory()
            shutil.move(str(self.directory), str(target))
            self.directory = target
        return self.published
