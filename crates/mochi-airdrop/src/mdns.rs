//! The AirDrop DNS-SD subset on AWDL. The browser uses an ephemeral
//! reply port, separate from the receiver's registered mDNS socket.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::time::{Duration, Instant};

use nix::{ifaddrs::getifaddrs, net::if_::if_nametoindex};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

const PORT: u16 = 5353;
const GROUP: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
const PTR: u16 = 12;
const TXT: u16 = 16;
const AAAA: u16 = 28;
const SRV: u16 = 33;
const ANY: u16 = 255;
const MAX_RECORDS: usize = 128;
const MAX_FILTERED: usize = 32;
const MAX_QUERIES: usize = 12;
pub(crate) const MAX_PACKET: usize = 9000;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Name(Vec<Vec<u8>>);

impl Name {
    fn service() -> Self {
        Self(
            [b"_airdrop".as_slice(), b"_tcp", b"local"]
                .map(Vec::from)
                .into(),
        )
    }

    fn identifier(&self, suffix: &Name) -> Option<String> {
        let [id, rest @ ..] = self.0.as_slice() else {
            return None;
        };
        (rest == suffix.0 && id.len() == 12 && id.iter().all(u8::is_ascii_hexdigit))
            .then(|| String::from_utf8_lossy(id).into_owned())
    }

    fn local_host(&self) -> bool {
        self.0.len() >= 2 && self.0.last().is_some_and(|part| part == b"local")
    }

    fn encode(&self, out: &mut Vec<u8>) {
        for label in &self.0 {
            out.push(label.len() as u8);
            out.extend_from_slice(label);
        }
        out.push(0);
    }
}

fn take<'a>(wire: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = pos.checked_add(len)?;
    let value = wire.get(*pos..end)?;
    *pos = end;
    Some(value)
}

fn number(wire: &[u8], pos: &mut usize) -> Option<u16> {
    Some(u16::from_be_bytes(take(wire, pos, 2)?.try_into().ok()?))
}

fn name(wire: &[u8], pos: &mut usize, field_end: usize) -> Option<Name> {
    let mut labels = Vec::new();
    let mut cursor = *pos;
    let mut expanded = 1;
    let mut jumps = 0;
    let mut limit = field_end;
    loop {
        let first = *take(wire, &mut cursor, 1)?.first()?;
        match first {
            0 => {
                if cursor > limit {
                    return None;
                }
                if jumps == 0 {
                    *pos = cursor;
                }
                return Some(Name(labels));
            }
            1..=63 => {
                expanded += usize::from(first) + 1;
                if expanded > 255 {
                    return None;
                }
                let label = take(wire, &mut cursor, first.into())?;
                if cursor > limit {
                    return None;
                }
                labels.push(label.to_ascii_lowercase());
            }
            0xc0..=0xff => {
                let low = take(wire, &mut cursor, 1)?[0];
                // DNS pointers may reference only a prior name. Keep an
                // independent hop limit and never read past the record field.
                let pointer = ((usize::from(first) & 0x3f) << 8) | usize::from(low);
                if cursor > limit || pointer < 12 || pointer >= cursor - 2 || jumps >= 32 {
                    return None;
                }
                if jumps == 0 {
                    *pos = cursor;
                }
                jumps += 1;
                limit = cursor - 2;
                cursor = pointer;
            }
            _ => return None,
        }
    }
}

#[derive(Debug)]
enum Record {
    Browse(Name),
    Service(Name, Name, u16),
    Address(Name, Ipv6Addr),
}

fn packet(wire: &[u8], suffix: &Name) -> Option<Vec<(Record, u32)>> {
    let mut at = 0;
    let id = number(wire, &mut at)?;
    let flags = number(wire, &mut at)?;
    // Same zero query ID as the legacy ephemeral browser. Ignore queries,
    // truncated replies and non-standard opcodes/error responses.
    if id != 0 || flags & 0xfa0f != 0x8000 {
        return None;
    }
    let questions = usize::from(number(wire, &mut at)?);
    let answers = usize::from(number(wire, &mut at)?);
    let authority = usize::from(number(wire, &mut at)?);
    let additional = usize::from(number(wire, &mut at)?);
    if questions + answers + authority + additional > MAX_RECORDS {
        return None;
    }
    for _ in 0..questions {
        name(wire, &mut at, wire.len())?;
        take(wire, &mut at, 4)?;
    }
    let mut records = Vec::new();
    for section in [answers, authority, additional].into_iter().enumerate() {
        for _ in 0..section.1 {
            let owner = name(wire, &mut at, wire.len())?;
            let kind = number(wire, &mut at)?;
            let class = number(wire, &mut at)?;
            let ttl = u32::from_be_bytes(take(wire, &mut at, 4)?.try_into().ok()?);
            let len = usize::from(number(wire, &mut at)?);
            let mut start = at;
            let data = take(wire, &mut at, len)?;
            if class & 0x7fff != 1 || section.0 == 1 {
                continue;
            }
            let record = match kind {
                PTR if owner == *suffix => {
                    let target = name(wire, &mut start, at)?;
                    (start == at && target.identifier(suffix).is_some())
                        .then_some(Record::Browse(target))
                }
                SRV if owner.identifier(suffix).is_some() && len >= 7 => {
                    start += 4; // priority/weight; a service instance has one endpoint
                    let port = number(wire, &mut start)?;
                    let host = name(wire, &mut start, at)?;
                    (start == at && port != 0 && host.local_host())
                        .then_some(Record::Service(owner, host, port))
                }
                AAAA if len == 16 && owner.local_host() => {
                    let address = Ipv6Addr::from(<[u8; 16]>::try_from(data).ok()?);
                    address
                        .is_unicast_link_local()
                        .then_some(Record::Address(owner, address))
                }
                _ => None,
            };
            if let Some(record) = record {
                records.push((record, ttl));
            }
        }
    }
    Some(records)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Endpoint {
    pub(crate) address: Ipv6Addr,
    pub(crate) port: u16,
}

#[derive(Debug)]
pub(crate) struct Announcement {
    pub(crate) id: String,
    pub(crate) endpoint: Endpoint,
    pub(crate) seen: Instant,
}

struct Entry<T> {
    value: T,
    seen: Instant,
    expires: Instant,
}

fn store<K: Ord, T: Eq>(map: &mut BTreeMap<K, Entry<T>>, key: K, value: T, ttl: u32, now: Instant) {
    if ttl == 0 {
        if map.get(&key).is_some_and(|old| old.value == value) {
            map.remove(&key);
        }
    } else if map.len() < MAX_RECORDS || map.contains_key(&key) {
        map.insert(
            key,
            Entry {
                value,
                seen: now,
                expires: now + Duration::from_secs(u64::from(ttl.min(120))),
            },
        );
    }
}

pub(crate) struct Cache {
    suffix: Name,
    browse: BTreeMap<Name, Entry<()>>,
    services: BTreeMap<Name, Entry<(Name, u16)>>,
    hosts: BTreeMap<Name, Entry<Ipv6Addr>>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            suffix: Name::service(),
            browse: BTreeMap::new(),
            services: BTreeMap::new(),
            hosts: BTreeMap::new(),
        }
    }
}

impl Cache {
    pub(crate) fn expire(&mut self, now: Instant) {
        self.browse.retain(|_, row| now < row.expires);
        self.services.retain(|_, row| now < row.expires);
        self.hosts.retain(|_, row| now < row.expires);
    }

    pub(crate) fn ingest(&mut self, wire: &[u8], now: Instant) {
        if wire.len() > MAX_PACKET {
            return;
        }
        let Some(records) = packet(wire, &self.suffix) else {
            return;
        };
        self.expire(now);
        for (record, ttl) in records {
            match record {
                Record::Browse(instance) => store(&mut self.browse, instance, (), ttl, now),
                Record::Service(instance, host, port) => {
                    store(&mut self.services, instance, (host, port), ttl, now);
                }
                Record::Address(host, address) => store(&mut self.hosts, host, address, ttl, now),
            }
        }
    }

    pub(crate) fn announcements(&self, own: &BTreeSet<Ipv6Addr>) -> Vec<Announcement> {
        let mut rows: Vec<_> = self
            .browse
            .iter()
            .filter_map(|(instance, ptr)| {
                let service = self.services.get(instance)?;
                let host = self.hosts.get(&service.value.0)?;
                let address = host.value;
                if own.contains(&address) {
                    return None;
                }
                Some(Announcement {
                    id: instance.identifier(&self.suffix)?,
                    endpoint: Endpoint {
                        address,
                        port: service.value.1,
                    },
                    // Only a fresh browse/SRV announcement of this exact service
                    // can refresh it; unrelated host records cannot.
                    seen: ptr.seen.max(service.seen),
                })
            })
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.seen));
        // A rotating instance can briefly overlap its predecessor in DNS.
        let mut occupied = BTreeSet::new();
        rows.retain(|row| occupied.insert((row.endpoint.address, row.endpoint.port)));
        rows.truncate(MAX_FILTERED);
        rows
    }

    pub(crate) fn query(&self) -> Vec<u8> {
        let mut questions = vec![(&self.suffix, PTR)];
        let mut queried = BTreeSet::new();
        for instance in self.browse.keys() {
            match self.services.get(instance) {
                None => questions.push((instance, SRV)),
                Some(srv)
                    if !self.hosts.contains_key(&srv.value.0) && queried.insert(&srv.value.0) =>
                {
                    questions.push((&srv.value.0, AAAA));
                }
                _ => {}
            }
            if questions.len() >= MAX_QUERIES {
                break;
            }
        }
        let mut wire = vec![0; 12];
        // Keep every query below an ordinary IPv6 MTU, even for long names.
        let mut count = 0u16;
        for (name, kind) in questions {
            let len = wire.len();
            name.encode(&mut wire);
            if wire.len() + 4 > 1200 {
                wire.truncate(len);
                break;
            }
            wire.extend_from_slice(&kind.to_be_bytes());
            wire.extend_from_slice(&1u16.to_be_bytes());
            count += 1;
        }
        wire[4..6].copy_from_slice(&count.to_be_bytes());
        wire
    }
}

pub(crate) struct Link {
    pub(crate) index: u32,
    pub(crate) own: BTreeSet<Ipv6Addr>,
    socket: UdpSocket,
}

pub(crate) fn local_awdl() -> io::Result<(u32, BTreeSet<Ipv6Addr>)> {
    let index = if_nametoindex("awdl0")?;
    let own: BTreeSet<_> = getifaddrs()?
        .filter_map(|interface| {
            if interface.interface_name != "awdl0" {
                return None;
            }
            let address = interface.address?;
            let v6 = address.as_sockaddr_in6()?.ip();
            v6.is_unicast_link_local().then_some(v6)
        })
        .collect();
    if own.is_empty() {
        return Err(io::ErrorKind::AddrNotAvailable.into());
    }
    Ok((index, own))
}

impl Link {
    pub(crate) fn open() -> io::Result<Self> {
        let (index, own) = local_awdl()?;
        let local = own
            .first()
            .copied()
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_only_v6(true)?;
        socket.set_multicast_if_v6(index)?;
        socket.set_multicast_hops_v6(255)?;
        socket.set_unicast_hops_v6(255)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SocketAddrV6::new(local, 0, 0, index).into())?;
        Ok(Self {
            index,
            own,
            socket: UdpSocket::from_std(socket.into())?,
        })
    }

    pub(crate) async fn send(&self, query: &[u8]) -> io::Result<()> {
        self.socket
            .send_to(query, SocketAddrV6::new(GROUP, PORT, 0, self.index))
            .await?;
        Ok(())
    }

    pub(crate) async fn receive(&self, bytes: &mut [u8]) -> io::Result<Option<usize>> {
        let (size, sender) = self.socket.recv_from(bytes).await?;
        Ok(match sender {
            SocketAddr::V6(sender)
                if sender.scope_id() == self.index
                    && sender.port() == PORT
                    && sender.ip().is_unicast_link_local()
                    && !self.own.contains(sender.ip()) =>
            {
                Some(size)
            }
            _ => None,
        })
    }
}

/// Native receiver's fixed DNS-SD identity. The displayed device name is
/// in the HTTPS response rather than the DNS hostname.
pub(crate) struct Service {
    service: Name,
    instance: Name,
    host: Name,
    address: Ipv6Addr,
    port: u16,
}

#[derive(Clone)]
struct Question {
    name: Name,
    kind: u16,
    unicast: bool,
}

impl Service {
    pub(crate) fn new(id: &str, address: Ipv6Addr, port: u16) -> io::Result<Self> {
        if id.len() != 12
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !address.is_unicast_link_local()
            || port == 0
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let service = Name::service();
        let mut instance = vec![id.as_bytes().to_vec()];
        instance.extend(service.0.iter().cloned());
        Ok(Self {
            service,
            instance: Name(instance),
            host: Name(vec![format!("mochi-{id}").into_bytes(), b"local".to_vec()]),
            address,
            port,
        })
    }

    fn response(&self, id: u16, questions: &[Question], legacy: bool, goodbye: bool) -> Vec<u8> {
        let mut wire = vec![0; 12];
        wire[0..2].copy_from_slice(&id.to_be_bytes());
        wire[2..4].copy_from_slice(&0x8400u16.to_be_bytes()); // QR + authoritative
        if legacy {
            wire[4..6].copy_from_slice(&(questions.len() as u16).to_be_bytes());
            for question in questions {
                question.name.encode(&mut wire);
                wire.extend(question.kind.to_be_bytes());
                wire.extend(1u16.to_be_bytes());
            }
        }
        let mut srv = vec![0; 4]; // priority and weight
        srv.extend(self.port.to_be_bytes());
        self.host.encode(&mut srv);
        let mut ptr = Vec::new();
        self.instance.encode(&mut ptr);
        let address = self.address.octets();
        let records = [
            (&self.service, PTR, ptr.as_slice()),
            (&self.instance, SRV, srv.as_slice()),
            (&self.instance, TXT, b"\x09flags=136"),
            (&self.host, AAAA, address.as_slice()),
        ];
        let ttl: u32 = if goodbye {
            0
        } else if legacy {
            10
        } else {
            120
        };
        let answers = |name: &Name, kind: u16| {
            questions.is_empty()
                || questions
                    .iter()
                    .any(|q| q.name == *name && (q.kind == ANY || q.kind == kind))
        };
        let mut count = 0u16;
        // Put the explicitly requested records before the related records.
        for is_answer in [true, false] {
            for (name, kind, data) in records {
                if answers(name, kind) != is_answer {
                    continue;
                }
                name.encode(&mut wire);
                wire.extend(kind.to_be_bytes());
                // PTR is shared; legacy unicast never uses cache flush.
                let class: u16 = if kind == PTR || legacy { 1 } else { 0x8001 };
                wire.extend(class.to_be_bytes());
                wire.extend(ttl.to_be_bytes());
                wire.extend((data.len() as u16).to_be_bytes());
                wire.extend_from_slice(data);
                if is_answer {
                    count += 1;
                }
            }
        }
        wire[6..8].copy_from_slice(&count.to_be_bytes());
        wire[10..12].copy_from_slice(&(4 - count).to_be_bytes());
        wire
    }

    fn answer(&self, packet: &[u8], source_port: u16) -> Option<(bool, Vec<u8>)> {
        if packet.len() > MAX_PACKET {
            return None;
        }
        let mut at = 0;
        let id = number(packet, &mut at)?;
        let flags = number(packet, &mut at)?;
        // No recursion/opcodes/replies; a truncated query can still carry
        // valid questions (the truncated part is the known-answer list).
        if flags & 0xfdff != 0 {
            return None;
        }
        let count = number(packet, &mut at)? as usize;
        if count == 0 || count > MAX_QUERIES {
            return None;
        }
        take(packet, &mut at, 6)?;
        let mut questions = Vec::with_capacity(count);
        for _ in 0..count {
            let name = name(packet, &mut at, packet.len())?;
            let kind = number(packet, &mut at)?;
            let class = number(packet, &mut at)?;
            let relevant = match kind {
                PTR => name == self.service,
                SRV | TXT => name == self.instance,
                AAAA => name == self.host,
                ANY => [&self.service, &self.instance, &self.host].contains(&&name),
                _ => false,
            };
            if relevant && class & 0x7fff == 1 {
                questions.push(Question {
                    name,
                    kind,
                    unicast: class & 0x8000 != 0,
                });
            }
        }
        if questions.is_empty() {
            return None;
        }
        let legacy = source_port != PORT;
        let unicast = legacy || questions.iter().all(|q| q.unicast);
        Some((
            unicast,
            self.response(if legacy { id } else { 0 }, &questions, legacy, false),
        ))
    }
}

pub(crate) struct Publisher {
    service: Service,
    socket: UdpSocket,
    index: u32,
    last_reply: Option<Instant>,
}

impl Publisher {
    pub(crate) fn open(service: Service, index: u32) -> io::Result<Self> {
        let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_only_v6(true)?;
        socket.bind_device(Some(b"awdl0"))?;
        socket.set_reuse_address(true)?;
        socket.set_multicast_all_v6(false)?;
        socket.set_multicast_if_v6(index)?;
        socket.set_multicast_hops_v6(255)?;
        socket.set_unicast_hops_v6(255)?;
        socket.set_multicast_loop_v6(false)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, PORT, 0, 0).into())?;
        socket.join_multicast_v6(&GROUP, index)?;
        Ok(Self {
            service,
            socket: UdpSocket::from_std(socket.into())?,
            index,
            last_reply: None,
        })
    }

    fn group(&self) -> SocketAddrV6 {
        SocketAddrV6::new(GROUP, PORT, 0, self.index)
    }

    pub(crate) async fn announce(&self, goodbye: bool) -> io::Result<()> {
        self.socket
            .send_to(&self.service.response(0, &[], false, goodbye), self.group())
            .await?;
        Ok(())
    }

    pub(crate) async fn respond(&mut self, bytes: &mut [u8]) -> io::Result<()> {
        let (len, source) = self.socket.recv_from(bytes).await?;
        let SocketAddr::V6(source) = source else {
            return Ok(());
        };
        if source.scope_id() != self.index
            || !source.ip().is_unicast_link_local()
            || *source.ip() == self.service.address
            || self
                .last_reply
                .is_some_and(|last| last.elapsed() < Duration::from_millis(120))
        {
            return Ok(());
        }
        if let Some((unicast, response)) = self.service.answer(&bytes[..len], source.port()) {
            self.last_reply = Some(Instant::now());
            self.socket
                .send_to(&response, if unicast { source } else { self.group() })
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rr(out: &mut Vec<u8>, owner: &[u8], kind: u16, ttl: u32, data: &[u8]) {
        out.extend_from_slice(owner);
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&ttl.to_be_bytes());
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
    }

    fn ptr(at: usize) -> [u8; 2] {
        ((at as u16) | 0xc000).to_be_bytes()
    }

    fn reply(id: &[u8; 12], ttl: u32, address: Ipv6Addr) -> Vec<u8> {
        let mut wire = vec![0, 0, 0x84, 0, 0, 1, 0, 1, 0, 0, 0, 2];
        Name::service().encode(&mut wire);
        wire.extend([0, PTR as u8, 0, 1]);
        let name_at = wire.len() + 12;
        let mut instance = vec![12];
        instance.extend(id);
        instance.extend(ptr(12));
        rr(&mut wire, &ptr(12), PTR, ttl, &instance);
        let host_at = wire.len() + 12 + 6;
        let mut data = vec![0, 0, 0, 0, 0x22, 0x43];
        Name(vec![b"iPhone".to_vec(), b"local".to_vec()]).encode(&mut data);
        rr(&mut wire, &ptr(name_at), SRV, ttl, &data);
        rr(&mut wire, &ptr(host_at), AAAA, ttl, &address.octets());
        wire
    }

    #[test]
    fn resolves_compressed_service_and_filters_own_address_and_non_awdl_destinations() {
        let mut cache = Cache::default();
        let address = "fe80::1234".parse().unwrap();
        let now = Instant::now();
        let bytes = reply(b"AABBCCDDEEFF", 12, address);
        cache.ingest(&bytes, now);
        let rows = cache.announcements(&BTreeSet::new());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "aabbccddeeff");
        assert_eq!(
            rows[0].endpoint,
            Endpoint {
                address,
                port: 8771
            }
        );
        assert!(cache.announcements(&BTreeSet::from([address])).is_empty());
        cache.expire(now + Duration::from_secs(13));
        assert!(cache.announcements(&BTreeSet::new()).is_empty());
        cache.ingest(&reply(b"111111111111", 12, Ipv6Addr::LOCALHOST), now);
        assert!(cache.announcements(&BTreeSet::new()).is_empty());
    }

    #[test]
    fn renewal_is_not_invented_and_rotation_and_goodbye_retire_the_exact_route() {
        let now = Instant::now();
        let address = "fe80::1234".parse().unwrap();
        let mut cache = Cache::default();
        let first = reply(b"000000000000", 15, address);
        cache.ingest(&first, now);
        let second = reply(b"000000000001", 15, address);
        cache.ingest(&second, now + Duration::from_secs(1));
        let current = cache.announcements(&BTreeSet::new());
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].id, "000000000001");
        assert_eq!(current[0].seen, now + Duration::from_secs(1));
        cache.ingest(
            &reply(b"000000000000", 0, address),
            now + Duration::from_secs(2),
        );
        // Both IDs shared the hostname in the fixture. A host goodbye drops
        // the common endpoint, so even the new service needs a new AAAA.
        assert!(cache.announcements(&BTreeSet::new()).is_empty());
        assert_eq!(&cache.query()[4..6], &[0, 2]);
        cache.ingest(&second, now + Duration::from_secs(3));
        assert_eq!(cache.announcements(&BTreeSet::new())[0].id, "000000000001");
    }

    #[test]
    fn building_a_query_and_rejecting_incomplete_or_other_dns_packets() {
        let mut cache = Cache::default();
        assert_eq!(
            cache.query(),
            b"\0\0\0\0\0\x01\0\0\0\0\0\0\x08_airdrop\x04_tcp\x05local\0\0\x0c\0\x01"
        );
        let mut bytes = reply(b"000000000000", 10, "fe80::5".parse().unwrap());
        let now = Instant::now();
        for end in 0..bytes.len() {
            cache.ingest(&bytes[..end], now);
        }
        assert!(cache.announcements(&BTreeSet::new()).is_empty());
        bytes[12..14].copy_from_slice(&ptr(12));
        cache.ingest(&bytes, now);
        assert!(cache.announcements(&BTreeSet::new()).is_empty());
        bytes = reply(b"000000000000", 10, "fe80::5".parse().unwrap());
        bytes[2] |= 0x02; // truncated DNS message
        cache.ingest(&bytes, now);
        assert!(cache.announcements(&BTreeSet::new()).is_empty());
    }

    #[test]
    fn native_advertisement_resolves_in_the_browser_and_goodbye_removes_it() {
        let ip = "fe80::aabb".parse().unwrap();
        let service = Service::new("001122aabbcc", ip, 8771).unwrap();
        let now = Instant::now();
        let mut cache = Cache::default();
        let announcement = service.response(0, &[], false, false);
        assert!(announcement
            .windows(b"flags=136".len())
            .any(|q| q == b"flags=136"));
        assert_eq!(announcement[6..8], [0, 4]);
        cache.ingest(&announcement, now);
        let rows = cache.announcements(&BTreeSet::new());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "001122aabbcc");
        assert_eq!(
            rows[0].endpoint,
            Endpoint {
                address: ip,
                port: 8771
            }
        );
        cache.ingest(&service.response(0, &[], false, true), now);
        assert!(cache.announcements(&BTreeSet::new()).is_empty());
    }

    #[test]
    fn native_answers_browse_questions_on_the_right_port_without_republishing_other_services() {
        let service = Service::new("001122aabbcc", "fe80::aabb".parse().unwrap(), 8771).unwrap();
        let mut query = Cache::default().query();
        let query_end = query.len();
        let (unicast, multicast) = service.answer(&query, PORT).unwrap();
        assert!(!unicast);
        assert_eq!(multicast[4..12], [0, 0, 0, 1, 0, 0, 0, 3]);
        let mut cache = Cache::default();
        cache.ingest(&multicast, Instant::now());
        assert_eq!(cache.announcements(&BTreeSet::new()).len(), 1);

        query[..2].copy_from_slice(&0xabcdu16.to_be_bytes());
        let (unicast, bytes) = service.answer(&query, 52000).unwrap();
        assert!(unicast);
        assert_eq!(&bytes[..2], &query[..2]);
        assert_eq!(&bytes[12..query_end], &query[12..]);
        let mut at = query_end;
        for _ in 0..4 {
            name(&bytes, &mut at, bytes.len()).unwrap();
            number(&bytes, &mut at).unwrap(); // record type
            assert_eq!(number(&bytes, &mut at), Some(1)); // no cache flush in legacy unicast
            assert_eq!(take(&bytes, &mut at, 4), Some(&10u32.to_be_bytes()[..]));
            let len = number(&bytes, &mut at).unwrap();
            take(&bytes, &mut at, len.into()).unwrap();
        }
        query[13..21].copy_from_slice(b"_scanner");
        assert!(service.answer(&query, 52000).is_none());
        assert!(service.answer(&multicast, PORT).is_none()); // never answer another response
        assert!(service.answer(&query[..10], PORT).is_none());
    }
}
