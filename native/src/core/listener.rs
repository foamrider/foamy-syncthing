//! Who listens on a plain-HTTP endpoint. Plain HTTP carries nothing a
//! listener could not repeat (device ID, version, headers), so what the
//! core knows about the listener comes from the kernel. The base form shows
//! only that this user or root owns it, not that it is Syncthing; only the
//! strong form ties it to a verified Syncthing process. Only keyless health
//! can use the base form. Credentialed writes require the selected lock.
//!
//! TCP, any address: `/proc/net/tcp` and `tcp6` list every socket with its
//! state, addresses, owner's uid and inode.
//!
//! - The connection must stay on this host: to loopback, or to an address
//!   of this host, which the kernel connects from that same address (the
//!   source of its local route; RFC 6724 rule 1). A remote Syncthing needs
//!   HTTPS, whose pinned certificate is the proof.
//! - The server side of this very connection (its local address is the
//!   peer, its remote address ours) shows which table's listener took it:
//!   an IPv4 socket's in `tcp`, an IPv6 socket's (dual stack, v4-mapped) in
//!   `tcp6`. It must be open (established, or a handshake the listener has
//!   not finished; not a side the server closed) and its user this user or
//!   root, also before the server accepts it (inode 0; it then shows the
//!   listener's user, or on some kernels user 0).
//! - The listening sockets in that table that can accept a connection to
//!   the peer: its address and the wildcard; in `tcp6` also, for an IPv4
//!   peer, its v4-mapped address and the v4-mapped wildcard
//!   (`[::ffff:0.0.0.0]`, which takes every IPv4 connection to the port and
//!   can share it with a v6-only `[::]`). For an IPv4 peer, the v4-mapped
//!   listeners of `tcp6` count in `tcp` too: `IPV6_ADDRFORM` moves an
//!   accepted v4-mapped socket into `tcp`. All of them must pass, at least
//!   one exist.
//! - Assumed: two listeners of one table share a port only by
//!   `SO_REUSEPORT`, which the kernel allows only between sockets of one
//!   user (stock Syncthing does not set it); a dual-stack `[::]` in `tcp6`
//!   beside an IPv4 listener of `tcp` needs it too, and is not checked for
//!   a connection in `tcp`.
//! - Base form: each of them belongs to this user or to root.
//! - Strong form, in addition: once the lifecycle code verified the
//!   Syncthing process that holds the data lock, and while that process
//!   lives (same pid, user and start time), it holds each of them open
//!   (`fd/<n>` is `socket:[inode]`). Credentialed TCP also requires its
//!   descriptor for the established server socket, with a nonzero inode
//!   and the exact reversed endpoint pair. When it has exited, the base form
//!   applies only to keyless health until the next verification.
//!
//! The transport (`http.rs`) reads both tables once before it connects and
//! after the connect. While accept is pending it makes at most six post-connect
//! checks. Both tables must be readable in each check. It writes on the
//! connection only when that table's listeners passed both times, in the
//! same form, and were the same sockets. A change of form (the verified
//! process exited, or the first check had none) is no proof: the
//! transport dials once more. A check that ends after the dial's deadline
//! is late, whatever it found. The tables cover this network namespace only: a socket
//! that isn't there is no proof. Bounds: 2 MiB per table plus one byte,
//! 16384 entries per table (connections in `TIME_WAIT` count too), 16
//! matching listeners, 4096 descriptors. The dial's deadline bounds the
//! reads, checked between chunks of a table and between descriptors.
//!
//! Unix socket: the connected socket's `SO_PEERCRED` names the process that
//! last called `listen` on the listening socket, as the kernel recorded it
//! then. Its uid must be this user's or root's. Strong form: while the
//! verified process lives, it must be that process (same pid). A pid the
//! kernel can't show in this pid namespace is 0 and matches no process.
//! These credentials belong to the connection, so one check after the
//! connect suffices.

use std::fs::File;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;

use rustix::fs::{Dir, Mode, OFlags, openat, readlinkat};

const MAX_TABLE_BYTES: u64 = 2 << 20;
const MAX_TABLE_ENTRIES: usize = 16384;
const MAX_LISTENERS: usize = 16;
const MAX_DESCRIPTORS: usize = 4096;
/// Socket states as the tables print them: `TCP_LISTEN`, and the states of
/// an open server side (`TCP_ESTABLISHED`; a handshake the listener has not
/// finished shows as `TCP_SYN_RECV`).
const LISTEN: u8 = 0x0A;
const ESTABLISHED: u8 = 0x01;
const SYN_RECV: u8 = 0x03;

/// Whether the dial's deadline has passed.
pub type Late<'a> = &'a dyn Fn() -> bool;

/// The Syncthing process the lifecycle code verified (the data lock's owner).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub pid: u32,
    /// Its start time (`stat` field 22), so a reused pid is another process.
    pub started: u64,
}

/// Whether a verified process holds every socket asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holding {
    All,
    NotAll,
    /// The process exited, or its pid now names another process.
    Gone,
}

/// Why a listener is no proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A table or the process's descriptors could not be read.
    Unreadable,
    /// A table is malformed or over its bounds.
    Malformed,
    /// No listening socket for the address in this network namespace.
    NotFound,
    /// More matching listeners than the bound.
    Ambiguous,
    /// A listener belongs to another user.
    Foreign,
    /// The verified process does not hold a listener.
    NotHeld,
    /// The kernel has not published the accepted socket or its descriptor yet.
    AcceptPending,
    /// The connection leaves this host (only HTTPS proves a remote peer).
    Remote,
    /// The listeners differ between the two checks.
    Changed,
    /// The same listeners passed both checks in another form: the verified
    /// process exited, or was verified, in between. The transport dials
    /// again.
    FormChanged,
    /// The dial's deadline passed.
    Late,
    /// The dial's deadline passed after the check found a refusal (any
    /// but `FormChanged`): a timeout, and the transport retires the kept
    /// connections, as for the refusal.
    RefusedLate,
}

/// What a check found, or `Late` when it ended after the dial's deadline,
/// whatever it found; `RefusedLate` when that was a refusal.
fn ended<T>(outcome: Result<T, Refusal>, late: Late) -> Result<T, Refusal> {
    match outcome {
        _ if !late() => outcome,
        Err(Refusal::Late | Refusal::FormChanged) | Ok(_) => Err(Refusal::Late),
        Err(_) => Err(Refusal::RefusedLate),
    }
}

/// A Unix-socket peer's credentials (`SO_PEERCRED`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Credentials {
    /// The process that called `listen`; 0 outside this pid namespace.
    pub pid: u32,
    pub uid: u32,
}

/// The first check, before a connect: for each address the dial may
/// reach, what `tcp` and `tcp6` prove, under the owner of that moment.
pub struct Before {
    /// An error when a table could not be read or the deadline passed.
    taken: Result<Taken, Refusal>,
}

/// How a table's listeners passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    /// Of this user or root.
    Base,
    /// Also held by the verified process.
    Strong,
}

/// What a table proves for one address: the form and the sorted inodes of
/// its listeners, or why they are no proof.
type Proof = Result<(Form, Vec<u64>), Refusal>;

/// What `tcp` and `tcp6` prove for one address.
type Proofs = [Proof; 2];

struct Taken {
    owner: Option<Owner>,
    proofs: Vec<(SocketAddr, Proofs)>,
}

/// The system reads, replaceable in tests. A read that finds `late` true
/// stops with `TimedOut`.
pub trait Source: Send + Sync {
    /// `/proc/net/tcp6` (`v6`) or `/proc/net/tcp`, at most `MAX_TABLE_BYTES`.
    fn table(&self, v6: bool, late: Late) -> io::Result<String>;
    /// Whether `owner` still lives and holds a socket with each of `inodes`
    /// (with none, whether it lives: `All` or `Gone`).
    fn holds(&self, owner: Owner, inodes: &[u64], late: Late) -> io::Result<Holding>;
    /// The peer credentials of a connected Unix socket.
    fn peer(&self, socket: BorrowedFd<'_>) -> io::Result<Credentials>;
}

/// The listener check for one endpoint.
pub struct Check {
    source: Box<dyn Source>,
    uid: u32,
    owner: Mutex<Option<Owner>>,
    require_owner: bool,
}

impl Check {
    pub fn new(source: Box<dyn Source>, uid: u32) -> Check {
        Check {
            source,
            uid,
            owner: Mutex::new(None),
            require_owner: false,
        }
    }

    /// This process's tables and descriptors, checked against its own user.
    pub fn system() -> Check {
        Check::new(Box::new(System), rustix::process::getuid().as_raw())
    }

    pub fn for_daemon(owner: Owner) -> Self {
        let mut check = Self::system();
        check.set_owner(owner);
        check.require_owner = true;
        check
    }

    /// Requires the strong form from now on, while `owner` lives. A later
    /// verification replaces it; a revocation leaves it, since only the
    /// process's exit ends what it proves. True when the owner changed.
    pub fn set_owner(&self, owner: Owner) -> bool {
        let mut slot = self.owner.lock().unwrap_or_else(|e| e.into_inner());
        let changed = *slot != Some(owner);
        *slot = Some(owner);
        changed
    }

    fn owner(&self) -> Option<Owner> {
        *self.owner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self, v6: bool, late: Late) -> Result<Vec<Row>, Refusal> {
        let text = self
            .source
            .table(v6, late)
            .map_err(|error| match error.kind() {
                io::ErrorKind::InvalidData => Refusal::Malformed,
                io::ErrorKind::TimedOut => Refusal::Late,
                _ => Refusal::Unreadable,
            })?;
        parse_table(&text, v6)
    }

    /// The first check, for a connect to one of `peers`: both tables, each
    /// read once, and what each proves for each peer.
    pub fn before(&self, peers: &[SocketAddr], late: Late) -> Before {
        let taken = self.take(peers, late);
        // Whatever the tables showed, a check that ended late is late: a
        // refusal found here counts only after a connect, and a late first
        // check leaves no time for one.
        Before {
            taken: if late() { Err(Refusal::Late) } else { taken },
        }
    }

    fn take(&self, peers: &[SocketAddr], late: Late) -> Result<Taken, Refusal> {
        let tables = match [self.read(false, late), self.read(true, late)] {
            [Ok(tcp), Ok(tcp6)] => [tcp, tcp6],
            [Err(Refusal::Late), _] | [_, Err(Refusal::Late)] => return Err(Refusal::Late),
            [Err(refusal), _] | [_, Err(refusal)] => return Err(refusal),
        };
        let owner = self.owner();
        let mut proofs = Vec::new();
        for &peer in peers {
            let proof = [
                self.proof(&tables, 0, peer, owner, late),
                self.proof(&tables, 1, peer, owner, late),
            ];
            if proof.contains(&Err(Refusal::Late)) {
                return Err(Refusal::Late);
            }
            proofs.push((peer, proof));
        }
        Ok(Taken { owner, proofs })
    }

    /// Whether a TCP connection from `local` to `peer` may carry a request:
    /// it stays on this host, its server side is open, in one table, and
    /// belongs to this user or root, and that table's listeners for `peer`
    /// passed `before` the connect and pass now, in the same form and the
    /// same sockets both times. A wildcard listener here proves nothing
    /// about a connection that left this host, nor a listener of one table
    /// about a connection the other table's listener took.
    #[cfg(test)]
    pub fn proven(
        &self,
        local: SocketAddr,
        peer: SocketAddr,
        before: &Before,
        late: Late,
    ) -> Result<(), Refusal> {
        self.proven_inodes(local, peer, before, late).map(drop)
    }

    pub fn proven_inodes(
        &self,
        local: SocketAddr,
        peer: SocketAddr,
        before: &Before,
        late: Late,
    ) -> Result<Vec<u64>, Refusal> {
        ended(self.compare(local, peer, before, late), late)
    }

    fn compare(
        &self,
        local: SocketAddr,
        peer: SocketAddr,
        before: &Before,
        late: Late,
    ) -> Result<Vec<u64>, Refusal> {
        let taken = before.taken.as_ref().map_err(|refusal| *refusal)?;
        let (here, there) = (canonical(local.ip()), canonical(peer.ip()));
        if !there.is_loopback() && here != there {
            return Err(Refusal::Remote);
        }
        let now = [self.read(false, late)?, self.read(true, late)?];
        let mut server = None;
        for (table, rows) in now.iter().enumerate() {
            for row in rows {
                if (row.state == ESTABLISHED || row.state == SYN_RECV)
                    && same(row.local, peer)
                    && same(row.remote, local)
                {
                    if !self.allowed(row.uid) {
                        return Err(Refusal::Foreign);
                    }
                    let accepted =
                        (row.state == ESTABLISHED && row.inode != 0).then_some(row.inode);
                    match server {
                        Some((seen, _)) if seen != table => return Err(Refusal::Ambiguous),
                        Some((_, first)) if self.require_owner && first != accepted => {
                            return Err(Refusal::Changed);
                        }
                        _ => server = Some((table, accepted)),
                    }
                }
            }
        }
        let (table, accepted) = server.ok_or(Refusal::NotFound)?;
        let (form, mut inodes) = taken
            .proofs
            .iter()
            .find(|(address, _)| same(*address, peer))
            .ok_or(Refusal::NotFound)?
            .1[table]
            .clone()?;
        // The first check's owner: a connection proven under it is not used
        // once the owner changed (the transport's generation).
        let (form_now, inodes_now) = self.proof(&now, table, peer, taken.owner, late)?;
        if inodes != inodes_now {
            return Err(Refusal::Changed);
        }
        if form != form_now {
            return Err(Refusal::FormChanged);
        }
        if self.require_owner {
            inodes.push(accepted.ok_or(Refusal::AcceptPending)?);
        }
        Ok(inodes)
    }

    /// Whether the listener behind a connected Unix socket proves the target.
    pub fn unix(&self, socket: BorrowedFd<'_>, late: Late) -> Result<(), Refusal> {
        ended(self.unix_peer(socket, late), late)
    }

    fn unix_peer(&self, socket: BorrowedFd<'_>, late: Late) -> Result<(), Refusal> {
        let peer = self.source.peer(socket).map_err(|_| Refusal::Unreadable)?;
        if !self.allowed(peer.uid) {
            return Err(Refusal::Foreign);
        }
        if let Some(owner) = self.owner() {
            match self.source.holds(owner, &[], late) {
                Ok(Holding::All) if peer.pid == owner.pid => {}
                Ok(Holding::All | Holding::NotAll) => return Err(Refusal::NotHeld),
                Ok(Holding::Gone) if !self.require_owner => {}
                Ok(Holding::Gone) => return Err(Refusal::NotHeld),
                Err(error) => return Err(unreadable(&error)),
            }
        }
        Ok(())
    }

    fn allowed(&self, uid: u32) -> bool {
        uid == self.uid || uid == 0
    }

    /// The sorted inodes of the listening sockets of `tables[table]` that
    /// can accept a connection to `peer`, each of this user or root.
    fn matching(
        &self,
        tables: &[Vec<Row>; 2],
        table: usize,
        peer: SocketAddr,
    ) -> Result<Vec<u64>, Refusal> {
        let peer_ip = canonical(peer.ip());
        // `IPV6_ADDRFORM` can move an IPv4 connection a v4-mapped listener
        // took into `tcp`.
        let mapped: &[Row] = if table == 0 && peer_ip.is_ipv4() {
            &tables[1]
        } else {
            &[]
        };
        let rows = tables[table].iter().chain(mapped.iter().filter(
            |row| matches!(row.local.ip(), IpAddr::V6(ip) if ip.to_ipv4_mapped().is_some()),
        ));
        let mut found: Vec<&Row> = Vec::new();
        for row in rows {
            if row.state == LISTEN
                && row.local.port() == peer.port()
                && accepts(row.local.ip(), peer_ip)
            {
                if found.len() == MAX_LISTENERS {
                    return Err(Refusal::Ambiguous);
                }
                found.push(row);
            }
        }
        if found.is_empty() {
            return Err(Refusal::NotFound);
        }
        if found.iter().any(|row| !self.allowed(row.uid)) {
            return Err(Refusal::Foreign);
        }
        let mut inodes: Vec<u64> = found.iter().map(|row| row.inode).collect();
        inodes.sort_unstable();
        inodes.dedup();
        Ok(inodes)
    }

    /// `matching`, and with `owner` (while it lives) held by the verified
    /// process: the strong form.
    fn proof(
        &self,
        tables: &[Vec<Row>; 2],
        table: usize,
        peer: SocketAddr,
        owner: Option<Owner>,
        late: Late,
    ) -> Proof {
        let inodes = self.matching(tables, table, peer)?;
        let Some(owner) = owner else {
            return Ok((Form::Base, inodes));
        };
        match self.source.holds(owner, &inodes, late) {
            Ok(Holding::All) => Ok((Form::Strong, inodes)),
            Ok(Holding::Gone) if !self.require_owner => Ok((Form::Base, inodes)),
            Ok(Holding::Gone) => Err(Refusal::NotHeld),
            Ok(Holding::NotAll) => Err(Refusal::NotHeld),
            Err(error) => Err(unreadable(&error)),
        }
    }
}

/// A failed descriptor read: late, or unreadable.
fn unreadable(error: &io::Error) -> Refusal {
    if error.kind() == io::ErrorKind::TimedOut {
        Refusal::Late
    } else {
        Refusal::Unreadable
    }
}

/// A v4-mapped IPv6 address is the IPv4 connection it carries.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn same(a: SocketAddr, b: SocketAddr) -> bool {
    canonical(a.ip()) == canonical(b.ip()) && a.port() == b.port()
}

/// Whether a socket listening on `listener` takes a connection to `peer`.
fn accepts(listener: IpAddr, peer: IpAddr) -> bool {
    match (listener, peer) {
        (IpAddr::V4(listener), IpAddr::V4(peer)) => listener == peer || listener.is_unspecified(),
        // A v4-mapped listener takes IPv4 connections: to its address, or,
        // mapped unspecified, to any.
        (IpAddr::V6(listener), IpAddr::V4(peer)) => {
            listener.is_unspecified()
                || listener
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped == peer || mapped.is_unspecified())
        }
        (IpAddr::V6(listener), IpAddr::V6(peer)) => listener == peer || listener.is_unspecified(),
        (IpAddr::V4(_), IpAddr::V6(_)) => false,
    }
}

/// One socket of a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
    local: SocketAddr,
    remote: SocketAddr,
    state: u8,
    uid: u32,
    inode: u64,
}

/// The sockets of one table. Every line after the header must have the
/// kernel's fields; a malformed line is no proof.
fn parse_table(text: &str, v6: bool) -> Result<Vec<Row>, Refusal> {
    let mut lines = text.lines();
    match lines.next() {
        // A missing table (no IPv6 in this kernel) lists nothing.
        None => return Ok(Vec::new()),
        Some(header) if header.trim_start().starts_with("sl") => {}
        Some(_) => return Err(Refusal::Malformed),
    }
    let mut rows = Vec::new();
    for (index, line) in lines.enumerate() {
        if index == MAX_TABLE_ENTRIES {
            return Err(Refusal::Malformed);
        }
        // sl, local address, remote address, state, queues, timer,
        // retransmits, uid, timeout, inode.
        let fields: Vec<&str> = line.split_ascii_whitespace().take(10).collect();
        let [_, local, remote, state, _, _, _, uid, _, inode] = fields[..] else {
            return Err(Refusal::Malformed);
        };
        let row = Row {
            local: parse_endpoint(local, v6).ok_or(Refusal::Malformed)?,
            remote: parse_endpoint(remote, v6).ok_or(Refusal::Malformed)?,
            state: u8::from_str_radix(state, 16).map_err(|_| Refusal::Malformed)?,
            uid: uid.parse().map_err(|_| Refusal::Malformed)?,
            inode: inode.parse().map_err(|_| Refusal::Malformed)?,
        };
        // Every listening socket has a file, so a zero inode is no socket of ours.
        if row.state == LISTEN && row.inode == 0 {
            return Err(Refusal::Malformed);
        }
        rows.push(row);
    }
    Ok(rows)
}

/// `address:port`, both in hex.
fn parse_endpoint(text: &str, v6: bool) -> Option<SocketAddr> {
    let (address, port) = text.split_once(':')?;
    if port.len() != 4 {
        return None;
    }
    Some(SocketAddr::new(
        parse_address(address, v6)?,
        u16::from_str_radix(port, 16).ok()?,
    ))
}

/// The kernel prints each 32-bit word of the address as the native-endian
/// number its bytes in memory (network order) make.
fn parse_address(hex: &str, v6: bool) -> Option<IpAddr> {
    let words = if v6 { 4 } else { 1 };
    if hex.len() != 8 * words || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0u8; 16];
    for word in 0..words {
        let value = u32::from_str_radix(&hex[8 * word..8 * word + 8], 16).ok()?;
        bytes[4 * word..4 * word + 4].copy_from_slice(&value.to_ne_bytes());
    }
    Some(if v6 {
        IpAddr::V6(Ipv6Addr::from(bytes))
    } else {
        IpAddr::V4(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]))
    })
}

/// A socket table, at most `MAX_TABLE_BYTES`. A kernel without IPv6 has no
/// `tcp6` table, which then lists nothing.
fn read_table(path: &Path, v6: bool, late: Late) -> io::Result<String> {
    match File::open(path) {
        Ok(file) => read_bounded(file, late),
        Err(error) if v6 && error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

/// Text of at most `MAX_TABLE_BYTES` (more is `InvalidData`), read in
/// chunks until `late` (`TimedOut`).
fn read_bounded(reader: impl Read, late: Late) -> io::Result<String> {
    let mut reader = reader.take(MAX_TABLE_BYTES + 1);
    let mut data = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        if late() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => data.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    if data.len() as u64 > MAX_TABLE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    String::from_utf8(data).map_err(|_| io::ErrorKind::InvalidData.into())
}

/// Whether the descriptor directory `fds` holds a socket with each of
/// `inodes`. At most `MAX_DESCRIPTORS` entries (`FileTooLarge`), checking
/// `late` between them (`TimedOut`).
pub(super) fn descriptors(
    process: &File,
    inodes: &[u64],
    late: Late,
) -> io::Result<Option<Vec<(u32, u64)>>> {
    let fds = openat(
        process,
        "fd",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    scan(&fds, inodes, late)
}

fn scan(
    fds: &rustix::fd::OwnedFd,
    inodes: &[u64],
    late: Late,
) -> io::Result<Option<Vec<(u32, u64)>>> {
    let mut found = Vec::new();
    let mut missing: Vec<u64> = inodes.to_vec();
    for (index, entry) in Dir::read_from(fds)?.enumerate() {
        if missing.is_empty() {
            break;
        }
        if late() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // The entries `.` and `..` come on top of the descriptors.
        if index == MAX_DESCRIPTORS + 2 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        // A descriptor closed since the listing has no link left.
        let Ok(target) = readlinkat(fds, entry.file_name(), Vec::new()) else {
            continue;
        };
        if let Some(inode) = target
            .to_bytes()
            .strip_prefix(b"socket:[")
            .and_then(|rest| rest.strip_suffix(b"]"))
            .and_then(|digits| std::str::from_utf8(digits).ok()?.parse::<u64>().ok())
            && missing.contains(&inode)
        {
            let fd = entry
                .file_name()
                .to_str()
                .ok()
                .and_then(|name| name.parse().ok())
                .ok_or(io::ErrorKind::InvalidData)?;
            found.push((fd, inode));
            missing.retain(|&wanted| wanted != inode);
        }
    }
    Ok(missing.is_empty().then_some(found))
}

/// A kept connection only needs its recorded descriptor slots checked.
pub(super) fn still_holds(process: &File, sockets: &[(u32, u64)], late: Late) -> bool {
    sockets.iter().all(|(fd, ino)| {
        !late()
            && readlinkat(process, format!("fd/{fd}"), Vec::new())
                .is_ok_and(|target| target.to_bytes() == format!("socket:[{ino}]").as_bytes())
    }) && !late()
}

/// The real tables and `/proc/<pid>`.
struct System;

impl Source for System {
    fn table(&self, v6: bool, late: Late) -> io::Result<String> {
        if v6 {
            read_table(Path::new("/proc/net/tcp6"), true, late)
        } else {
            read_table(Path::new("/proc/net/tcp"), false, late)
        }
    }

    fn holds(&self, owner: Owner, inodes: &[u64], late: Late) -> io::Result<Holding> {
        let dir = match File::open(format!("/proc/{}", owner.pid)) {
            Ok(dir) => dir,
            Err(error) if super::systemd::disappeared(&error) => return Ok(Holding::Gone),
            Err(error) => return Err(error),
        };
        let same = |dir: &File| -> io::Result<bool> {
            if dir.metadata()?.uid() != rustix::process::getuid().as_raw() {
                return Ok(false);
            }
            Ok(super::systemd::live_process(dir)?.is_some_and(|p| p.started == owner.started))
        };
        let gone = |error: io::Error| {
            if super::systemd::disappeared(&error) {
                Ok(Holding::Gone)
            } else {
                Err(error)
            }
        };
        match same(&dir) {
            Ok(true) => {}
            Ok(false) => return Ok(Holding::Gone),
            Err(error) => return gone(error),
        }
        let all = match descriptors(&dir, inodes, late) {
            Ok(found) => found.is_some(),
            Err(error) => return gone(error),
        };
        // The descriptors must be the verified process's, not a successor's.
        match same(&dir) {
            Ok(true) => {}
            Ok(false) => return Ok(Holding::Gone),
            Err(error) => return gone(error),
        }
        Ok(if all { Holding::All } else { Holding::NotAll })
    }

    fn peer(&self, socket: BorrowedFd<'_>) -> io::Result<Credentials> {
        // libc, not rustix: rustix's UCred keeps the pid as a nonzero Pid,
        // and the kernel reports 0 for a process outside this pid namespace.
        let mut credentials = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let size = std::mem::size_of::<libc::ucred>();
        let mut length = size as libc::socklen_t;
        // SAFETY: `credentials` is a writable ucred, any bit pattern of its
        // three integers is valid, and `length` holds its size.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut credentials).cast(),
                &mut length,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if length as usize != size {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Credentials {
            pid: u32::try_from(credentials.pid).unwrap_or(0),
            uid: credentials.uid,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsFd;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    use crate::core::client::tests::{peer, reply};
    use crate::core::client::{ApiKey, Client, Code};
    use crate::core::http::{Address, Failure, Transport};

    const HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
    const HEADER6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
    /// Another user.
    const OTHER: u32 = 4242;
    const TIME_WAIT: u8 = 0x06;
    const FIN_WAIT2: u8 = 0x05;

    /// The test's own user, which owns the real sockets the tests make.
    fn me() -> u32 {
        rustix::process::getuid().as_raw()
    }

    fn at(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    /// The kernel's text for an address.
    fn hex(ip: IpAddr) -> String {
        let bytes: Vec<u8> = match ip {
            IpAddr::V4(v4) => v4.octets().to_vec(),
            IpAddr::V6(v6) => v6.octets().to_vec(),
        };
        bytes
            .chunks(4)
            .map(|word| format!("{:08X}", u32::from_ne_bytes(word.try_into().unwrap())))
            .collect()
    }

    /// One table line as the kernel prints it.
    fn row(local: SocketAddr, remote: SocketAddr, state: u8, uid: u32, inode: u64) -> String {
        format!(
            "   0: {}:{:04X} {}:{:04X} {state:02X} 00000000:00000000 00:00000000 00000000 {uid:>5}        0 {inode} 1 0000000000000000 100 0 0 10 0\n",
            hex(local.ip()),
            local.port(),
            hex(remote.ip()),
            remote.port()
        )
    }

    /// A listening socket on `address` (an IPv4 address for `tcp`, IPv6
    /// for `tcp6`).
    fn listening(address: &str, port: u16, uid: u32, inode: u64) -> String {
        let ip: IpAddr = address.parse().unwrap();
        let any = if ip.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        row(
            SocketAddr::new(ip, port),
            SocketAddr::new(any, 0),
            LISTEN,
            uid,
            inode,
        )
    }

    /// The server side of a connection from `client` to `server`, written
    /// in the table of the family `server` is written in.
    fn accepted(server: &str, client: &str, uid: u32, inode: u64) -> String {
        row(at(server), at(client), ESTABLISHED, uid, inode)
    }

    /// A deadline that never passes.
    fn on_time() -> bool {
        false
    }

    /// A step run on one table read (counted from 0).
    type Hook = (usize, Box<dyn FnOnce() + Send>);

    /// Tables and descriptor answers in the order a test wants them. Like
    /// the system's reads, a read that starts late is `TimedOut`.
    #[derive(Default)]
    struct Fake {
        /// (tcp, tcp6) for each read; the last one repeats.
        tables: Mutex<VecDeque<(io::Result<String>, io::Result<String>)>>,
        /// Each strong-form answer in turn; the last one repeats.
        holding: Mutex<VecDeque<io::Result<Holding>>>,
        credentials: Mutex<Option<io::Result<Credentials>>>,
        /// Add the real tables' connections to or from this port.
        connections: Option<u16>,
        /// Table reads begun so far.
        reads: Arc<AtomicUsize>,
        /// The read that lasts until the deadline has passed.
        stall: Option<usize>,
        hook: Mutex<Option<Hook>>,
    }

    impl Fake {
        fn new(tcp: &str, tcp6: &str) -> Fake {
            let fake = Fake::default();
            fake.then(Ok(format!("{HEADER}{tcp}")), Ok(format!("{HEADER6}{tcp6}")));
            fake
        }

        fn then(&self, tcp: io::Result<String>, tcp6: io::Result<String>) -> &Fake {
            self.tables.lock().unwrap().push_back((tcp, tcp6));
            self
        }

        fn holding(self, answer: io::Result<Holding>) -> Fake {
            self.holding.lock().unwrap().push_back(answer);
            self
        }

        fn credentials(self, answer: io::Result<Credentials>) -> Fake {
            *self.credentials.lock().unwrap() = Some(answer);
            self
        }

        /// The listening sockets these tables give, with the connections
        /// of the real tables to or from `port` (only this test's, so the
        /// other sockets of the machine don't count).
        fn with_connections(mut self, port: u16) -> Fake {
            self.connections = Some(port);
            self
        }

        fn stalling(mut self, read: usize) -> Fake {
            self.stall = Some(read);
            self
        }

        fn on_read(self, read: usize, step: impl FnOnce() + Send + 'static) -> Fake {
            *self.hook.lock().unwrap() = Some((read, Box::new(step)));
            self
        }
    }

    fn copy<T: Copy>(result: &io::Result<T>) -> io::Result<T> {
        match result {
            Ok(value) => Ok(*value),
            Err(error) => Err(io::Error::new(error.kind(), "fake")),
        }
    }

    fn copy_text(result: &io::Result<String>) -> io::Result<String> {
        match result {
            Ok(text) => Ok(text.clone()),
            Err(error) => Err(io::Error::new(error.kind(), "fake")),
        }
    }

    /// The port of a table's `address:port` field.
    fn port_of(field: &str) -> Option<u16> {
        u16::from_str_radix(field.rsplit_once(':')?.1, 16).ok()
    }

    impl Source for Fake {
        fn table(&self, v6: bool, late: Late) -> io::Result<String> {
            if late() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let read = self.reads.fetch_add(1, Ordering::SeqCst);
            let hook = self.hook.lock().unwrap().take_if(|(at, _)| *at == read);
            if let Some((_, step)) = hook {
                step();
            }
            if self.stall == Some(read) {
                // A read the deadline overtakes; the test's request deadline is short.
                while !late() {
                    std::thread::park_timeout(Duration::from_millis(1));
                }
            }
            let mut answer = {
                let mut tables = self.tables.lock().unwrap();
                // A check reads tcp6 last: the next check gets the next pair.
                let (tcp, tcp6) = tables.front().unwrap();
                let answer = if v6 { copy_text(tcp6) } else { copy_text(tcp) };
                if v6 && tables.len() > 1 {
                    tables.pop_front();
                }
                answer
            };
            if let Some(port) = self.connections
                && let Ok(text) = &mut answer
            {
                let path = if v6 {
                    "/proc/net/tcp6"
                } else {
                    "/proc/net/tcp"
                };
                for line in std::fs::read_to_string(path).unwrap().lines().skip(1) {
                    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
                    if fields.get(3) != Some(&"0A")
                        && fields[1..3]
                            .iter()
                            .any(|field| port_of(field) == Some(port))
                    {
                        text.push_str(line);
                        text.push('\n');
                    }
                }
            }
            answer
        }

        fn holds(&self, _: Owner, _: &[u64], _: Late) -> io::Result<Holding> {
            let mut holding = self.holding.lock().unwrap();
            let answer = copy(holding.front().expect("no strong form expected"));
            if holding.len() > 1 {
                holding.pop_front();
            }
            answer
        }

        fn peer(&self, _: BorrowedFd<'_>) -> io::Result<Credentials> {
            match self.credentials.lock().unwrap().as_ref() {
                Some(answer) => copy(answer),
                None => panic!("no Unix socket expected"),
            }
        }
    }

    fn check(fake: Fake) -> Check {
        Check::new(Box::new(fake), me())
    }

    fn local(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// What `tcp` and `tcp6` each prove for a connection to `peer` (a
    /// table that can't be read: both nothing).
    fn proofs(check: &Check, peer: SocketAddr) -> [Result<Vec<u64>, Refusal>; 2] {
        match check.before(&[peer], &on_time).taken {
            Ok(taken) => taken.proofs[0]
                .1
                .clone()
                .map(|proof| proof.map(|(_, inodes)| inodes)),
            Err(refusal) => [Err(refusal), Err(refusal)],
        }
    }

    fn owner_of(pid: u32) -> Owner {
        let dir = File::open(format!("/proc/{pid}")).unwrap();
        let started = crate::core::systemd::live_process(&dir)
            .unwrap()
            .unwrap()
            .started;
        Owner { pid, started }
    }

    #[test]
    fn authenticated_unix_peer_refuses_a_departed_owner_and_accepts_its_verified_successor() {
        let socket = File::open("/dev/null").unwrap();
        let peer = Credentials { pid: 8, uid: me() };
        for (owner, holding, expected) in [
            (7, Holding::Gone, Err(Refusal::NotHeld)),
            (7, Holding::All, Err(Refusal::NotHeld)),
            (8, Holding::All, Ok(())),
        ] {
            let mut check = check(Fake::default().credentials(Ok(peer)).holding(Ok(holding)));
            check.require_owner = true;
            check.set_owner(Owner {
                pid: owner,
                started: 9,
            });
            assert_eq!(check.unix(socket.as_fd(), &on_time), expected);
        }
    }

    #[test]
    fn authenticated_tcp_pins_the_accepted_socket_for_this_tuple() {
        let peer = local(8384);
        let client = local(50000);
        let proc = scratch("accepted-socket");
        let process = File::open(&proc).unwrap();
        let fds = proc.join("fd");
        std::fs::create_dir(&fds).unwrap();
        for (slot, inode) in [(3, 11), (4, 54), (5, 55)] {
            std::os::unix::fs::symlink(format!("socket:[{inode}]"), fds.join(slot.to_string()))
                .unwrap();
        }
        for (state, accepted_inode) in [(SYN_RECV, 0), (ESTABLISHED, 0), (ESTABLISHED, 53)] {
            let tcp = [
                listening("127.0.0.1", 8384, me(), 11),
                row(peer, local(50001), ESTABLISHED, me(), 54),
                row(client, peer, ESTABLISHED, me(), 55),
                row(peer, client, state, me(), accepted_inode),
            ]
            .concat();
            let mut check = check(Fake::new(&tcp, "").holding(Ok(Holding::All)));
            check.require_owner = true;
            check.set_owner(Owner {
                pid: 17,
                started: 93,
            });
            let before = check.before(&[peer], &on_time);
            let proof = check.proven_inodes(client, peer, &before, &on_time);
            if accepted_inode == 0 {
                assert!(proof.is_err());
                continue;
            }
            let inodes = proof.unwrap();
            assert!(
                super::descriptors(&process, &inodes, &on_time)
                    .unwrap()
                    .is_none()
            );
            let accepted = fds.join("6");
            std::os::unix::fs::symlink("socket:[53]", &accepted).unwrap();
            let slots = super::descriptors(&process, &inodes, &on_time)
                .unwrap()
                .unwrap();
            assert!(still_holds(&process, &slots, &on_time));
            std::fs::remove_file(accepted).unwrap();
            assert!(!still_holds(&process, &slots, &on_time));
        }
        std::fs::remove_dir_all(proc).unwrap();
    }

    #[test]
    fn addresses_parse_as_the_kernel_prints_them() {
        for text in ["127.0.0.1", "0.0.0.0", "10.1.2.3"] {
            let ip: IpAddr = text.parse().unwrap();
            assert_eq!(parse_address(&hex(ip), false), Some(ip), "{text}");
        }
        for text in ["::1", "::", "::ffff:127.0.0.1", "fe80::1:2"] {
            let ip: IpAddr = text.parse().unwrap();
            assert_eq!(parse_address(&hex(ip), true), Some(ip), "{text}");
        }
        assert_eq!(parse_address("0100007", false), None);
        assert_eq!(parse_address("0100007G", false), None);
        assert_eq!(parse_address("0100007F", true), None);
        assert_eq!(parse_endpoint("0100007F:20C0", false), Some(local(8384)));
        assert_eq!(parse_endpoint("0100007F:20C", false), None);
        assert_eq!(parse_endpoint("0100007F", false), None);
    }

    #[test]
    fn each_table_proves_its_own_exact_and_wildcard_listeners() {
        let tcp = [
            listening("127.0.0.1", 8384, me(), 11),
            listening("0.0.0.0", 8384, me(), 12),
            listening("127.0.0.2", 8384, OTHER, 13),
            listening("127.0.0.1", 8385, OTHER, 14),
            // Connections to the port don't count.
            accepted("127.0.0.1:8384", "127.0.0.1:50000", OTHER, 15),
        ]
        .concat();
        let tcp6 = [
            listening("::", 8384, 0, 21),
            listening("::ffff:127.0.0.1", 8384, me(), 22),
            listening("::1", 8384, me(), 23),
            // The v4-mapped wildcard takes every IPv4 connection to the port.
            listening("::ffff:0.0.0.0", 8384, me(), 24),
            listening("::ffff:127.0.0.2", 8384, OTHER, 25),
        ]
        .concat();
        let check = check(Fake::new(&tcp, &tcp6));
        // An IPv4 connection: in `tcp` also the v4-mapped listeners of
        // `tcp6`, whose accepted sockets `IPV6_ADDRFORM` can move there.
        assert_eq!(
            proofs(&check, local(8384)),
            [Ok(vec![11, 12, 22, 24]), Ok(vec![21, 22, 24])]
        );
        assert_eq!(
            proofs(&check, at("[::ffff:127.0.0.1]:8384")),
            [Ok(vec![11, 12, 22, 24]), Ok(vec![21, 22, 24])]
        );
        assert_eq!(
            proofs(&check, at("[::1]:8384")),
            [Err(Refusal::NotFound), Ok(vec![21, 23])]
        );
        // Another user's mapped wildcard beside our IPv6-only wildcard
        // could take an IPv4 connection.
        let beside = [
            listening("::", 8384, me(), 21),
            listening("::ffff:0.0.0.0", 8384, OTHER, 22),
        ]
        .concat();
        let check = super::tests::check(Fake::new("", &beside));
        assert_eq!(proofs(&check, local(8384))[1], Err(Refusal::Foreign));
        assert_eq!(proofs(&check, at("[::1]:8384"))[1], Ok(vec![21]));
    }

    #[test]
    fn every_listener_must_belong_to_this_user_or_root() {
        let mine = listening("127.0.0.1", 8384, me(), 11);
        let root = listening("0.0.0.0", 8384, 0, 12);
        let foreign = listening("0.0.0.0", 8384, OTHER, 12);
        let proof = |tcp: &str| proofs(&check(Fake::new(tcp, "")), local(8384))[0].clone();
        assert_eq!(proof(&mine), Ok(vec![11]));
        assert_eq!(proof(&format!("{mine}{root}")), Ok(vec![11, 12]));
        // Another user's wildcard listener could take the connection too.
        assert_eq!(proof(&format!("{mine}{foreign}")), Err(Refusal::Foreign));
    }

    #[test]
    fn missing_unreadable_malformed_or_oversized_tables_are_no_proof() {
        let tcp = |fake: Fake| proofs(&check(fake), local(8384))[0].clone();
        // No listener in this network namespace.
        assert_eq!(
            tcp(Fake::new(&listening("127.0.0.1", 8385, me(), 11), "")),
            Err(Refusal::NotFound)
        );
        let fake = Fake::default();
        fake.then(
            Err(io::ErrorKind::PermissionDenied.into()),
            Ok(String::new()),
        );
        assert_eq!(tcp(fake), Err(Refusal::Unreadable));
        // Over the byte bound (read_limited's InvalidData).
        let fake = Fake::default();
        fake.then(Err(io::ErrorKind::InvalidData.into()), Ok(String::new()));
        assert_eq!(tcp(fake), Err(Refusal::Malformed));
        let mine = listening("127.0.0.1", 8384, me(), 11);
        let zero = row(local(8384), at("0.0.0.0:0"), LISTEN, me(), 0);
        for bad in [
            "   0: 0100007F:20C0 00000000:0000 0A\n".to_string(),
            zero,
            mine.replace("0100007F:", "0100007X:"),
            mine.replace(" 0A ", " 0X "),
            mine.replace(&format!(" {} ", me()), " me "),
        ] {
            let fake = Fake::default();
            fake.then(Ok(format!("{HEADER}{mine}{bad}")), Ok(String::new()));
            assert_eq!(tcp(fake), Err(Refusal::Malformed), "{bad}");
        }
        let fake = Fake::default();
        fake.then(Ok(mine.clone()), Ok(String::new()));
        assert_eq!(tcp(fake), Err(Refusal::Malformed));
        // At most 16384 entries per table, at most 16 matching listeners.
        let other = accepted("127.0.0.1:1", "127.0.0.1:2", me(), 9);
        let full = format!("{mine}{}", other.repeat(MAX_TABLE_ENTRIES - 1));
        assert_eq!(tcp(Fake::new(&full, "")), Ok(vec![11]));
        let over = format!("{full}{other}");
        assert_eq!(tcp(Fake::new(&over, "")), Err(Refusal::Malformed));
        let many: String = (1..=MAX_LISTENERS as u64 + 1)
            .map(|inode| listening("127.0.0.1", 8384, me(), inode))
            .collect();
        assert_eq!(tcp(Fake::new(&many, "")), Err(Refusal::Ambiguous));
    }

    #[test]
    fn a_verified_process_must_hold_every_listener_while_it_lives() {
        let owner = Owner { pid: 7, started: 9 };
        let strong = |tcp: &str, holding| {
            let check = check(Fake::new(tcp, "").holding(holding));
            check.set_owner(owner);
            proofs(&check, local(8384))[0].clone()
        };
        let mine = format!(
            "{}{}",
            listening("127.0.0.1", 8384, me(), 11),
            listening("0.0.0.0", 8384, 0, 12)
        );
        assert_eq!(strong(&mine, Ok(Holding::All)), Ok(vec![11, 12]));
        assert_eq!(strong(&mine, Ok(Holding::NotAll)), Err(Refusal::NotHeld));
        assert_eq!(
            strong(&mine, Err(io::ErrorKind::PermissionDenied.into())),
            Err(Refusal::Unreadable)
        );
        // Once it exited, the base form decides.
        assert_eq!(strong(&mine, Ok(Holding::Gone)), Ok(vec![11, 12]));
        let foreign = listening("127.0.0.1", 8384, OTHER, 11);
        assert_eq!(strong(&foreign, Ok(Holding::Gone)), Err(Refusal::Foreign));
        // Another user's socket the verified process holds (inherited or
        // passed to it) is still another user's.
        assert_eq!(strong(&foreign, Ok(Holding::All)), Err(Refusal::Foreign));
    }

    /// (name, local, peer, tcp before, tcp6 before, tcp now, tcp6 now, proven)
    type Case<'a> = (
        &'a str,
        &'a str,
        &'a str,
        String,
        String,
        String,
        String,
        bool,
    );

    #[test]
    fn the_table_whose_listener_took_the_connection_decides() {
        let me = me();
        let mine4 = listening("0.0.0.0", 8384, me, 12);
        let mine6 = listening("::", 8384, me, 21);
        let foreign6 = listening("::", 8384, OTHER, 21);
        let foreign_mapped = listening("::ffff:0.0.0.0", 8384, OTHER, 22);
        let mine_mapped = listening("::ffff:0.0.0.0", 8384, me, 22);
        let foreign_mapped_lo = listening("::ffff:127.0.0.1", 8384, OTHER, 23);
        let lo = "127.0.0.1:50000";
        let row4 = accepted("127.0.0.1:8384", lo, me, 30);
        let mapped = accepted(
            "[::ffff:127.0.0.1]:8384",
            "[::ffff:127.0.0.1]:50000",
            me,
            30,
        );
        let here = accepted("192.0.2.5:8384", "192.0.2.5:50000", me, 30);
        let here6 = accepted("[2001:db8::5]:8384", "[2001:db8::5]:50000", me, 30);
        let cases: Vec<Case> = vec![
            (
                "loopback",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{row4}"),
                String::new(),
                true,
            ),
            (
                "another loopback address",
                lo,
                "127.0.0.2:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{}", accepted("127.0.0.2:8384", lo, me, 30)),
                String::new(),
                true,
            ),
            (
                "an address of this host",
                "192.0.2.5:50000",
                "192.0.2.5:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{here}"),
                String::new(),
                true,
            ),
            (
                "an IPv6 address of this host",
                "[2001:db8::5]:50000",
                "[2001:db8::5]:8384",
                String::new(),
                mine6.clone(),
                String::new(),
                format!("{mine6}{here6}"),
                true,
            ),
            (
                "an IPv4 connection a dual-stack listener took",
                lo,
                "127.0.0.1:8384",
                String::new(),
                mine6.clone(),
                String::new(),
                format!("{mine6}{mapped}"),
                true,
            ),
            // Another user's v6-only wildcard can't take an IPv4 connection.
            (
                "another user's IPv6 wildcard beside ours",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                foreign6.clone(),
                format!("{mine4}{row4}"),
                foreign6.clone(),
                true,
            ),
            // Our v6-only wildcard proves nothing about an IPv4 listener
            // that appeared, took the connection and closed.
            (
                "an IPv4 listener gone after it took the connection",
                lo,
                "127.0.0.1:8384",
                String::new(),
                mine6.clone(),
                row4.clone(),
                mine6.clone(),
                false,
            ),
            (
                "the dual-stack listener's table with nothing before",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                mine4.clone(),
                format!("{mine6}{mapped}"),
                false,
            ),
            (
                "another host",
                "192.0.2.5:50000",
                "198.51.100.7:8384",
                mine4.clone(),
                String::new(),
                format!(
                    "{mine4}{}",
                    accepted("198.51.100.7:8384", "192.0.2.5:50000", me, 30)
                ),
                String::new(),
                false,
            ),
            (
                "no server side",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                mine4.clone(),
                String::new(),
                false,
            ),
            (
                "only a closed earlier connection",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!(
                    "{mine4}{}",
                    row(at("127.0.0.1:8384"), at(lo), TIME_WAIT, 0, 0)
                ),
                String::new(),
                false,
            ),
            (
                "two server sides",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                mine6.clone(),
                format!("{mine4}{row4}"),
                format!("{mine6}{mapped}"),
                false,
            ),
            // The kernel repeats a row when the table grows during the read:
            // one socket, whose rows must each show an allowed user.
            (
                "a repeated row of the server side",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{row4}{row4}"),
                String::new(),
                true,
            ),
            (
                "a repeated row of the server side with another user",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{row4}{}", accepted("127.0.0.1:8384", lo, OTHER, 30)),
                String::new(),
                false,
            ),
            (
                "another user's first row of the server side, repeated",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{}{row4}", accepted("127.0.0.1:8384", lo, OTHER, 30)),
                String::new(),
                false,
            ),
            // Not accepted yet: inode 0, and some kernels show user 0.
            (
                "a connection not accepted yet",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{}", accepted("127.0.0.1:8384", lo, 0, 0)),
                String::new(),
                true,
            ),
            // Its row shows the user of the listener that took it.
            (
                "a connection not accepted yet, shown as another user's",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{}", accepted("127.0.0.1:8384", lo, OTHER, 0)),
                String::new(),
                false,
            ),
            // Another user's `[::ffff:0.0.0.0]` shares the port with our
            // IPv6-only `[::]` and takes the IPv4 connection.
            (
                "another user's mapped IPv4 wildcard beside our IPv6 wildcard",
                lo,
                "127.0.0.1:8384",
                String::new(),
                format!("{mine6}{foreign_mapped}"),
                String::new(),
                format!(
                    "{mine6}{foreign_mapped}{}",
                    accepted("[::ffff:127.0.0.1]:8384", "[::ffff:127.0.0.1]:50000", 0, 0)
                ),
                false,
            ),
            (
                "our mapped IPv4 wildcard",
                lo,
                "127.0.0.1:8384",
                String::new(),
                mine_mapped.clone(),
                String::new(),
                format!("{mine_mapped}{mapped}"),
                true,
            ),
            (
                "a connection another user accepted",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{}", accepted("127.0.0.1:8384", lo, OTHER, 30)),
                String::new(),
                false,
            ),
            (
                "a connection root accepted",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!("{mine4}{}", accepted("127.0.0.1:8384", lo, 0, 30)),
                String::new(),
                true,
            ),
            // A server side the listener closed again: the kernel shows it
            // with user 0 and inode 0, like one not accepted yet.
            (
                "a server side closed after it took the connection",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!(
                    "{mine4}{}",
                    row(at("127.0.0.1:8384"), at(lo), FIN_WAIT2, 0, 0)
                ),
                String::new(),
                false,
            ),
            (
                "a handshake the listener has not finished",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!(
                    "{mine4}{}",
                    row(at("127.0.0.1:8384"), at(lo), SYN_RECV, me, 0)
                ),
                String::new(),
                true,
            ),
            // `IPV6_ADDRFORM` moved the socket another user's v4-mapped
            // listener accepted into `tcp`.
            (
                "another user's v4-mapped listener, its connection in tcp",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                foreign_mapped_lo.clone(),
                format!("{mine4}{row4}"),
                foreign_mapped_lo.clone(),
                false,
            ),
            (
                "our v4-mapped listener, its connection in tcp",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                mine_mapped.clone(),
                format!("{mine4}{row4}"),
                mine_mapped.clone(),
                true,
            ),
            (
                "another listener now",
                lo,
                "127.0.0.1:8384",
                mine4.clone(),
                String::new(),
                format!("{}{row4}", listening("0.0.0.0", 8384, me, 13)),
                String::new(),
                false,
            ),
        ];
        for (name, client, server, tcp, tcp6, tcp_now, tcp6_now, proven) in cases {
            let fake = Fake::new(&tcp, &tcp6);
            fake.then(
                Ok(format!("{HEADER}{tcp_now}")),
                Ok(format!("{HEADER6}{tcp6_now}")),
            );
            let check = check(fake);
            let before = check.before(&[at(server)], &on_time);
            assert_eq!(
                check
                    .proven(at(client), at(server), &before, &on_time)
                    .is_ok(),
                proven,
                "{name}"
            );
        }
        // Either table that can't be read, before or after, is no proof,
        // also when the connection is in the other one.
        let table = |readable: bool, text: String| {
            if readable {
                Ok(text)
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        };
        for (tcp_before, tcp6_before, tcp_after, tcp6_after) in [
            (false, true, true, true),
            (true, false, true, true),
            (true, true, false, true),
            (true, true, true, false),
        ] {
            let fake = Fake::default();
            fake.then(
                table(tcp_before, format!("{HEADER}{mine4}")),
                table(tcp6_before, HEADER6.to_string()),
            );
            fake.then(
                table(tcp_after, format!("{HEADER}{mine4}{row4}")),
                table(tcp6_after, HEADER6.to_string()),
            );
            let check = check(fake);
            let peer = at("127.0.0.1:8384");
            let before = check.before(&[peer], &on_time);
            assert_eq!(
                check.proven(at(lo), peer, &before, &on_time),
                Err(Refusal::Unreadable),
                "{tcp_before} {tcp6_before} {tcp_after} {tcp6_after}"
            );
        }
    }

    #[test]
    fn the_strong_form_must_pass_before_and_after_the_connect() {
        let lo = "127.0.0.1:50000";
        let peer = at("127.0.0.1:8384");
        let mine = listening("0.0.0.0", 8384, me(), 12);
        let taken = format!("{mine}{}", accepted("127.0.0.1:8384", lo, me(), 30));
        let strong = |before: Holding, after: Holding| {
            let fake = Fake::new(&mine, "").holding(Ok(before)).holding(Ok(after));
            fake.then(Ok(format!("{HEADER}{taken}")), Ok(HEADER6.to_string()));
            let check = check(fake);
            check.set_owner(Owner { pid: 7, started: 9 });
            let first = check.before(&[peer], &on_time);
            check.proven(at(lo), peer, &first, &on_time)
        };
        assert_eq!(strong(Holding::All, Holding::All), Ok(()));
        assert_eq!(strong(Holding::Gone, Holding::Gone), Ok(()));
        assert_eq!(strong(Holding::NotAll, Holding::All), Err(Refusal::NotHeld));
        assert_eq!(strong(Holding::All, Holding::NotAll), Err(Refusal::NotHeld));
        // The process exited between the checks: the same listeners, but
        // the strong form before and the base form after, is no proof.
        assert_eq!(
            strong(Holding::All, Holding::Gone),
            Err(Refusal::FormChanged)
        );
        assert_eq!(
            strong(Holding::Gone, Holding::All),
            Err(Refusal::FormChanged)
        );
    }

    #[test]
    fn the_check_after_the_connect_uses_the_first_checks_owner() {
        // A process verified between the checks that does not hold the
        // listener: the transport's generation, not this check, keeps the
        // connection unused.
        let lo = "127.0.0.1:50000";
        let peer = at("127.0.0.1:8384");
        let mine = listening("0.0.0.0", 8384, me(), 12);
        let taken = format!("{mine}{}", accepted("127.0.0.1:8384", lo, me(), 30));
        let fake = Fake::new(&mine, "").holding(Ok(Holding::NotAll));
        fake.then(Ok(format!("{HEADER}{taken}")), Ok(HEADER6.to_string()));
        let check = check(fake);
        let first = check.before(&[peer], &on_time);
        check.set_owner(Owner { pid: 7, started: 9 });
        assert_eq!(check.proven(at(lo), peer, &first, &on_time), Ok(()));
    }

    /// A Transport for `port` with `fake` as its listener check.
    fn checked_client(port: u16, check: Arc<Check>) -> Client {
        let address = Address::Tcp {
            host: "127.0.0.1".into(),
            port,
        };
        Client::new(
            Transport::new(address, None).with_listener_check(check),
            ApiKey::new("listener-Canary-5".into()),
            "http",
            format!("http://127.0.0.1:{port}"),
        )
    }

    fn status_ok(_: usize, _: &str) -> String {
        reply("200 OK", "", r#"{"myID":"X"}"#)
    }

    #[test]
    fn the_key_goes_only_on_a_connection_whose_listener_passed_both_checks() {
        // The tables name the real peer's port and add the real connections;
        // only the listening sockets they list differ.
        let tables = |port: u16, before: String, after: Option<String>| {
            let fake = Fake::default();
            fake.then(Ok(format!("{HEADER}{before}")), Ok(HEADER6.to_string()));
            if let Some(after) = after {
                fake.then(Ok(format!("{HEADER}{after}")), Ok(HEADER6.to_string()));
            }
            fake.with_connections(port)
        };
        let cases: [(&str, &dyn Fn(u16) -> Check); 5] = [
            ("another user's listener", &|port| {
                check(tables(port, listening("127.0.0.1", port, OTHER, 11), None))
            }),
            ("a listener the verified process does not hold", &|port| {
                let fake = tables(port, listening("127.0.0.1", port, me(), 11), None);
                let check = check(fake.holding(Ok(Holding::NotAll)));
                check.set_owner(Owner { pid: 7, started: 9 });
                check
            }),
            ("an unreadable table", &|port| {
                let fake = Fake::default();
                fake.then(
                    Err(io::ErrorKind::PermissionDenied.into()),
                    Ok(String::new()),
                );
                check(fake.with_connections(port))
            }),
            ("a listener gone after the connect", &|port| {
                check(tables(
                    port,
                    listening("127.0.0.1", port, me(), 11),
                    Some(String::new()),
                ))
            }),
            ("a listener replaced after the connect", &|port| {
                let after = listening("127.0.0.1", port, me(), 12);
                check(tables(
                    port,
                    listening("127.0.0.1", port, me(), 11),
                    Some(after),
                ))
            }),
        ];
        for (name, make) in cases {
            let (port, heads) = peer(status_ok);
            let result = checked_client(port, Arc::new(make(port))).status();
            let heads = heads.lock().unwrap().clone();
            assert!(
                heads.iter().all(|head| !head.contains("listener-Canary-5")),
                "{name}: the key went out: {heads:?}"
            );
            let error = result
                .err()
                .unwrap_or_else(|| panic!("{name}: the request succeeded"));
            assert_eq!(
                (error.code, error.message.as_str()),
                (Code::Unverified, "Syncthing endpoint could not be verified"),
                "{name}"
            );
        }
        // The same listener both times: the request goes out with the key,
        // also beside another user's IPv6 wildcard, which can't take it.
        for tcp6 in [String::new(), listening("::", 0, OTHER, 21)] {
            let (port, heads) = peer(status_ok);
            let tcp6 = tcp6.replace(":0000 ", &format!(":{port:04X} "));
            let fine = check(
                Fake::new(&listening("127.0.0.1", port, me(), 11), &tcp6).with_connections(port),
            );
            assert_eq!(
                checked_client(port, Arc::new(fine)).status().unwrap().my_id,
                "X",
                "{tcp6}"
            );
            assert!(heads.lock().unwrap()[0].contains("X-API-Key: listener-Canary-5\r\n"));
        }
    }

    /// A loopback peer that keeps each connection open and answers every
    /// request on it with `status_ok`, recording each request head. With
    /// `hold`, it reports the second request on the first channel and
    /// answers it once the second channel says so. The receiver gets, for
    /// each connection the client closed, how many requests it carried.
    fn keep_alive_peer(
        hold: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    ) -> (u16, Arc<Mutex<Vec<String>>>, mpsc::Receiver<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        let (closed, ended) = mpsc::channel();
        let hold = Arc::new(Mutex::new(hold));
        // A thread for each connection; this one stays blocked in `accept`
        // until the test binary exits.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let (seen, closed, hold) = (Arc::clone(&seen), closed.clone(), Arc::clone(&hold));
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    let mut carried = 0;
                    loop {
                        let mut head = String::new();
                        while !head.ends_with("\r\n\r\n") {
                            match reader.read_line(&mut head) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                        if !head.ends_with("\r\n\r\n") {
                            let _ = closed.send(carried);
                            break;
                        }
                        carried += 1;
                        let count = {
                            let mut seen = seen.lock().unwrap();
                            seen.push(head);
                            seen.len()
                        };
                        if count == 2
                            && let Some((arrived, release)) = hold.lock().unwrap().take()
                        {
                            arrived.send(()).unwrap();
                            release.recv().unwrap();
                        }
                        let body = r#"{"myID":"X"}"#;
                        let answer = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if writer.write_all(answer.as_bytes()).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (port, heads, ended)
    }

    /// Waits for the peer to see the client close a connection that carried
    /// `requests` (bounded, so a connection kept open fails the test).
    fn closed_after(ended: &mpsc::Receiver<usize>, requests: usize) -> bool {
        let until = Instant::now() + Duration::from_secs(10);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match ended.recv_timeout(left) {
                Ok(carried) if carried == requests => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        false
    }

    fn strong_after_base(port: u16) -> Arc<Check> {
        let fake = Fake::new(&listening("127.0.0.1", port, me(), 11), "")
            .with_connections(port)
            .holding(Ok(Holding::NotAll));
        Arc::new(check(fake))
    }

    #[test]
    fn a_kept_connection_is_not_used_again_once_the_strong_form_applies() {
        let owner = Owner { pid: 7, started: 9 };
        let (port, heads, _) = keep_alive_peer(None);
        let client = checked_client(port, strong_after_base(port));
        // The base form admits the connection, which stays open.
        assert_eq!(client.status().unwrap().my_id, "X");
        assert_eq!(client.status().unwrap().my_id, "X");
        assert_eq!(heads.lock().unwrap().len(), 2);
        // A verified process that doesn't hold the listener: the kept
        // connection is not reused, and a new one fails the strong form.
        client.verified_owner(owner);
        assert_eq!(client.status().unwrap_err().code, Code::Unverified);
        assert_eq!(heads.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_request_in_flight_while_the_owner_changes_keeps_its_connection_out_of_the_pool() {
        let owner = Owner { pid: 7, started: 9 };
        let (arrived, arrival) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (port, heads, ended) = keep_alive_peer(Some((arrived, gate)));
        let client = Arc::new(checked_client(port, strong_after_base(port)));
        assert_eq!(client.status().unwrap().my_id, "X");
        let in_flight = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || client.status().map(|status| status.my_id))
        };
        // The peer has the second request: it is on the kept connection.
        arrival.recv().unwrap();
        client.verified_owner(owner);
        release.send(()).unwrap();
        assert_eq!(in_flight.join().unwrap().unwrap(), "X");
        // The request finishes, and its connection closes instead of going
        // back to the pool. (Bounded, so a kept connection fails the test.)
        assert!(closed_after(&ended, 2));
        assert_eq!(client.status().unwrap_err().code, Code::Unverified);
        assert_eq!(heads.lock().unwrap().len(), 2);
    }

    #[test]
    fn an_owner_change_during_the_dial_keeps_the_request_off_that_connection() {
        let dial = |holding: Holding| {
            let (port, heads, _) = keep_alive_peer(None);
            let shared: Arc<std::sync::OnceLock<std::sync::Weak<Client>>> = Arc::default();
            let change = Arc::clone(&shared);
            // Read 3 is the last of the check after the connect: the
            // lifecycle code verifies a process meanwhile.
            let fake = Fake::new(&listening("127.0.0.1", port, me(), 11), "")
                .with_connections(port)
                .holding(Ok(holding))
                .on_read(3, move || {
                    let client = change.get().and_then(std::sync::Weak::upgrade).unwrap();
                    client.verified_owner(Owner { pid: 7, started: 9 });
                });
            let client = Arc::new(checked_client(port, Arc::new(check(fake))));
            shared.set(Arc::downgrade(&client)).unwrap();
            let result = client.status().map(|status| status.my_id);
            let heads = heads.lock().unwrap().clone();
            (result.map_err(|error| error.code), heads.len())
        };
        // The connection proven under the earlier owner carries nothing; a
        // new one must pass the strong form.
        assert_eq!(dial(Holding::NotAll), (Err(Code::Unverified), 0));
        assert_eq!(dial(Holding::All), (Ok("X".to_string()), 1));
    }

    #[test]
    fn a_dial_that_fails_the_check_retires_the_kept_connections() {
        let (arrived, arrival) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (port, heads, _) = keep_alive_peer(Some((arrived, gate)));
        let table = |uid| Ok(format!("{HEADER}{}", listening("127.0.0.1", port, uid, 11)));
        // The first dial's two checks pass; every later dial meets another
        // user's listener.
        let fake = Fake::default();
        fake.then(table(me()), Ok(HEADER6.to_string()));
        fake.then(table(me()), Ok(HEADER6.to_string()));
        fake.then(table(OTHER), Ok(HEADER6.to_string()));
        let client = Arc::new(checked_client(
            port,
            Arc::new(check(fake.with_connections(port))),
        ));
        assert_eq!(client.status().unwrap().my_id, "X");
        // The kept connection is in use while another request dials.
        let in_flight = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || client.status().map(|status| status.my_id))
        };
        arrival.recv().unwrap();
        assert_eq!(client.status().unwrap_err().code, Code::Unverified);
        release.send(()).unwrap();
        assert_eq!(in_flight.join().unwrap().unwrap(), "X");
        // That connection is not used again: the next request dials, and
        // fails the check.
        assert_eq!(client.status().unwrap_err().code, Code::Unverified);
        assert_eq!(heads.lock().unwrap().len(), 2);
    }

    fn checked_transport(port: u16, check: Check) -> Arc<Transport> {
        let address = Address::Tcp {
            host: "127.0.0.1".into(),
            port,
        };
        Arc::new(Transport::new(address, None).with_listener_check(Arc::new(check)))
    }

    fn status_of(transport: &Transport, method: &str, body: Option<&[u8]>) -> Result<u16, String> {
        transport
            .request(method, "/rest/x", &[], body, Duration::from_secs(30), 1024)
            .map(|response| response.status)
            .map_err(|failure| format!("{failure:?}"))
    }

    #[test]
    fn a_kept_connection_retired_before_the_write_dials_again_for_every_method() {
        for method in ["GET", "POST", "PATCH", "DELETE"] {
            let (port, heads, _) = keep_alive_peer(None);
            let fake = Fake::new(&listening("127.0.0.1", port, me(), 11), "")
                .with_connections(port)
                .holding(Ok(Holding::All));
            let transport = checked_transport(port, check(fake));
            assert_eq!(status_of(&transport, "GET", None), Ok(200));
            // The kept connection is handed out, then an owner change
            // retires it before a byte is written.
            let weak = Arc::downgrade(&transport);
            transport.before_next_write(move || {
                weak.upgrade()
                    .unwrap()
                    .verified_owner(Owner { pid: 7, started: 9 });
            });
            assert_eq!(status_of(&transport, method, None), Ok(200), "{method}");
            assert_eq!(heads.lock().unwrap().len(), 2, "{method}");
        }
    }

    #[test]
    fn an_owner_change_waits_for_a_request_being_written() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // A small receive buffer (inherited by the accepted socket), so the
        // body below outgrows the buffers whatever `tcp_rmem` allows.
        rustix::net::sockopt::set_socket_recv_buffer_size(&listener, 4096).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (writing, started) = mpsc::channel();
        let (drain, drained) = mpsc::channel::<()>();
        let peer = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            // The first byte: the request is being written. The rest waits.
            let mut first = [0u8; 1];
            reader.read_exact(&mut first).unwrap();
            writing.send(()).unwrap();
            drained.recv().unwrap();
            let mut length = 0u64;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
            }
            let read = io::copy(&mut (&mut reader).take(length), &mut io::sink()).unwrap();
            let mut writer = stream;
            writer
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            read
        });
        let fake = Fake::new(&listening("127.0.0.1", port, me(), 11), "").with_connections(port);
        let transport = checked_transport(port, check(fake));
        // More than the socket buffers hold: the write blocks until the
        // peer reads. The sender's buffer grows up to the `tcp_wmem`
        // maximum (4 MiB by default), which this test assumes is below
        // 32 MiB.
        let body = vec![b'x'; 32 << 20];
        let posting = {
            let transport = Arc::clone(&transport);
            std::thread::spawn(move || status_of(&transport, "POST", Some(&body)))
        };
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        let (done, changed) = mpsc::channel();
        let changing = {
            let transport = Arc::clone(&transport);
            std::thread::spawn(move || {
                transport.verified_owner(Owner { pid: 7, started: 9 });
                done.send(()).unwrap();
            })
        };
        // The new generation waits until that write is done (a waiting
        // owner change fails only if it is slower than this, never wrongly).
        let early = changed.recv_timeout(Duration::from_millis(300));
        drain.send(()).unwrap();
        assert_eq!(posting.join().unwrap(), Ok(200));
        assert_eq!(peer.join().unwrap(), 32 << 20);
        assert_eq!(changed.recv_timeout(Duration::from_secs(10)), Ok(()));
        changing.join().unwrap();
        assert!(early.is_err(), "the owner changed during the write");
    }

    #[test]
    fn a_new_owner_closes_the_kept_connections() {
        let (port, _, ended) = keep_alive_peer(None);
        let client = checked_client(port, strong_after_base(port));
        assert_eq!(client.status().unwrap().my_id, "X");
        client.verified_owner(Owner { pid: 7, started: 9 });
        assert!(closed_after(&ended, 1));
    }

    #[test]
    fn a_dial_that_fails_the_check_closes_the_kept_connections() {
        let (arrived, arrival) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (port, _, ended) = keep_alive_peer(Some((arrived, gate)));
        let table = |uid| Ok(format!("{HEADER}{}", listening("127.0.0.1", port, uid, 11)));
        let (finished, in_flight_done) = mpsc::channel();
        let in_flight_done = Mutex::new(in_flight_done);
        // Read 4 starts the second dial: the request in flight then ends
        // and puts its connection back, before that dial fails the check.
        let fake = Fake::default().on_read(4, move || {
            release.send(()).unwrap();
            in_flight_done.lock().unwrap().recv().unwrap();
        });
        fake.then(table(me()), Ok(HEADER6.to_string()));
        fake.then(table(me()), Ok(HEADER6.to_string()));
        fake.then(table(OTHER), Ok(HEADER6.to_string()));
        let client = Arc::new(checked_client(
            port,
            Arc::new(check(fake.with_connections(port))),
        ));
        assert_eq!(client.status().unwrap().my_id, "X");
        let in_flight = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || {
                let result = client.status().map(|status| status.my_id);
                finished.send(()).unwrap();
                result
            })
        };
        arrival.recv().unwrap();
        assert_eq!(client.status().unwrap_err().code, Code::Unverified);
        assert_eq!(in_flight.join().unwrap().unwrap(), "X");
        assert!(closed_after(&ended, 2));
    }

    #[test]
    fn a_change_of_form_between_the_checks_dials_again() {
        // Verified before the connect; exited before the check after it.
        let (port, heads, _) = keep_alive_peer(None);
        let fake = Fake::new(&listening("127.0.0.1", port, me(), 11), "")
            .with_connections(port)
            .holding(Ok(Holding::All))
            .holding(Ok(Holding::Gone));
        let check = check(fake);
        check.set_owner(Owner { pid: 7, started: 9 });
        let client = checked_client(port, Arc::new(check));
        assert_eq!(client.status().unwrap().my_id, "X");
        assert_eq!(heads.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_second_change_of_form_ends_unverified() {
        let (port, heads, _) = keep_alive_peer(None);
        let fake = Fake::new(&listening("127.0.0.1", port, me(), 11), "")
            .with_connections(port)
            .holding(Ok(Holding::All))
            .holding(Ok(Holding::Gone))
            .holding(Ok(Holding::All))
            .holding(Ok(Holding::Gone));
        let reads = Arc::clone(&fake.reads);
        let check = check(fake);
        check.set_owner(Owner { pid: 7, started: 9 });
        let client = checked_client(port, Arc::new(check));
        // A third dial would pass: the last answer (gone) repeats.
        assert_eq!(client.status().unwrap_err().code, Code::Unverified);
        assert_eq!(heads.lock().unwrap().len(), 0);
        // Two dials, four table reads each.
        assert_eq!(reads.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn a_second_change_of_form_closes_the_kept_connections() {
        let (arrived, arrival) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (port, _, ended) = keep_alive_peer(Some((arrived, gate)));
        let (finished, in_flight_done) = mpsc::channel();
        let in_flight_done = Mutex::new(in_flight_done);
        // Read 4 starts the second dial: the request in flight then ends
        // and puts its connection back, before that dial goes stale twice.
        let fake = Fake::new(&listening("127.0.0.1", port, me(), 11), "")
            .with_connections(port)
            .holding(Ok(Holding::All))
            .holding(Ok(Holding::All))
            .holding(Ok(Holding::All))
            .holding(Ok(Holding::Gone))
            .holding(Ok(Holding::All))
            .holding(Ok(Holding::Gone))
            .on_read(4, move || {
                release.send(()).unwrap();
                in_flight_done.lock().unwrap().recv().unwrap();
            });
        let check = check(fake);
        check.set_owner(Owner { pid: 7, started: 9 });
        let client = Arc::new(checked_client(port, Arc::new(check)));
        assert_eq!(client.status().unwrap().my_id, "X");
        let in_flight = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || {
                let result = client.status().map(|status| status.my_id);
                finished.send(()).unwrap();
                result
            })
        };
        arrival.recv().unwrap();
        assert_eq!(client.status().unwrap_err().code, Code::Unverified);
        assert_eq!(in_flight.join().unwrap().unwrap(), "X");
        assert!(closed_after(&ended, 2));
    }

    #[test]
    fn a_late_check_that_found_a_refusal_closes_the_kept_connections() {
        let (arrived, arrival) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (port, _, ended) = keep_alive_peer(Some((arrived, gate)));
        let table = |uid| Ok(format!("{HEADER}{}", listening("127.0.0.1", port, uid, 11)));
        // Dial 1 passes (reads 0 to 3). Dial 2: the first check passes
        // (reads 4, 5); the check after the connect meets another user's
        // listener (read 6), and its last read (7) ends after the deadline.
        let fake = Fake::default();
        fake.then(table(me()), Ok(HEADER6.to_string()));
        fake.then(table(me()), Ok(HEADER6.to_string()));
        fake.then(table(me()), Ok(HEADER6.to_string()));
        fake.then(table(OTHER), Ok(HEADER6.to_string()));
        let transport = checked_transport(port, check(fake.with_connections(port).stalling(7)));
        assert_eq!(status_of(&transport, "GET", None), Ok(200));
        let in_flight = {
            let transport = Arc::clone(&transport);
            std::thread::spawn(move || status_of(&transport, "GET", None))
        };
        arrival.recv().unwrap();
        let late = transport.request(
            "GET",
            "/rest/x",
            &[],
            None,
            Duration::from_millis(300),
            1024,
        );
        // Still a timeout to the caller.
        assert!(matches!(late, Err(Failure::Timeout)), "{:?}", late.err());
        release.send(()).unwrap();
        assert_eq!(in_flight.join().unwrap(), Ok(200));
        // The connection kept from dial 1 is not used again.
        assert!(closed_after(&ended, 2));
    }

    #[test]
    fn a_check_that_ends_after_the_deadline_is_late() {
        let lo = "127.0.0.1:50000";
        let peer = at("127.0.0.1:8384");
        let mine = listening("0.0.0.0", 8384, me(), 12);
        let taken = format!("{mine}{}", accepted("127.0.0.1:8384", lo, me(), 30));
        let fake = || {
            let fake = Fake::new(&mine, "");
            fake.then(Ok(format!("{HEADER}{taken}")), Ok(HEADER6.to_string()));
            let reads = Arc::clone(&fake.reads);
            (check(fake), reads)
        };
        // The deadline passes during the last read of the first check.
        let (first, reads) = fake();
        let after_two = || reads.load(Ordering::SeqCst) >= 2;
        assert!(matches!(
            first.before(&[peer], &after_two).taken,
            Err(Refusal::Late)
        ));
        // During the last read of the check after the connect.
        let (second, reads) = fake();
        let after_four = || reads.load(Ordering::SeqCst) >= 4;
        let before = second.before(&[peer], &after_four);
        assert!(before.taken.is_ok());
        assert_eq!(
            second.proven(at(lo), peer, &before, &after_four),
            Err(Refusal::Late)
        );
        // A descriptor scan the deadline stopped.
        let strong = check(Fake::new(&mine, "").holding(Err(io::ErrorKind::TimedOut.into())));
        strong.set_owner(Owner { pid: 7, started: 9 });
        assert!(matches!(
            strong.before(&[peer], &on_time).taken,
            Err(Refusal::Late)
        ));
        // The last read ends late and finds no server side: late, with
        // the refusal it found.
        let gone = Fake::new(&mine, "");
        let reads = Arc::clone(&gone.reads);
        let gone = check(gone);
        let after_four = || reads.load(Ordering::SeqCst) >= 4;
        let before = gone.before(&[peer], &after_four);
        assert_eq!(
            gone.proven(at(lo), peer, &before, &after_four),
            Err(Refusal::RefusedLate)
        );
        // A Unix check that ends late, whether it passed or not.
        let socket = File::open("/dev/null").unwrap();
        let ended = || true;
        for (uid, late) in [(me(), Refusal::Late), (OTHER, Refusal::RefusedLate)] {
            let unix = check(Fake::default().credentials(Ok(Credentials { pid: 7, uid })));
            assert_eq!(unix.unix(socket.as_fd(), &ended), Err(late));
        }
    }

    #[test]
    fn a_listener_check_past_the_dial_deadline_is_a_timeout() {
        let request = |port: u16, fake: Fake| {
            let address = Address::Tcp {
                host: "127.0.0.1".into(),
                port,
            };
            let transport =
                Transport::new(address, None).with_listener_check(Arc::new(check(fake)));
            let started = Instant::now();
            let result = transport.request(
                "GET",
                "/rest/system/status",
                &[("X-API-Key", "listener-Canary-5")],
                None,
                Duration::from_millis(200),
                1024,
            );
            (result.err(), started.elapsed())
        };
        // The first check outlasts the deadline: no connect follows.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mine = listening("127.0.0.1", port, me(), 11);
        let (failure, took) = request(port, Fake::new(&mine, "").stalling(0));
        assert!(matches!(failure, Some(Failure::Timeout)), "{failure:?}");
        assert!(took < Duration::from_secs(2), "{took:?}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // The check after the connect outlasts it: nothing is written.
        let (port, heads) = peer(status_ok);
        let mine = listening("127.0.0.1", port, me(), 11);
        let fake = Fake::new(&mine, "").with_connections(port).stalling(2);
        let (failure, _) = request(port, fake);
        assert!(matches!(failure, Some(Failure::Timeout)), "{failure:?}");
        assert!(heads.lock().unwrap().iter().all(String::is_empty));
    }

    #[test]
    fn nothing_listening_is_still_a_disconnect() {
        // A stopped Syncthing stays an outage: the refused connect decides,
        // not the empty table.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let client = checked_client(port, Arc::new(check(Fake::new("", ""))));
        assert_eq!(client.health().unwrap_err().code, Code::Disconnected);
    }

    #[test]
    fn a_unix_peer_must_be_this_user_and_while_it_lives_the_verified_process() {
        let owner = Owner { pid: 7, started: 9 };
        let socket = File::open("/dev/null").unwrap();
        let peer = |pid, uid| Ok(Credentials { pid, uid });
        let base = |credentials| {
            check(Fake::default().credentials(credentials)).unix(socket.as_fd(), &on_time)
        };
        assert_eq!(base(peer(7, me())), Ok(()));
        assert_eq!(base(peer(7, 0)), Ok(()));
        assert_eq!(base(peer(7, 4242)), Err(Refusal::Foreign));
        assert_eq!(
            base(Err(io::ErrorKind::PermissionDenied.into())),
            Err(Refusal::Unreadable)
        );
        let strong = |credentials, holding| {
            let check = check(Fake::default().credentials(credentials).holding(holding));
            check.set_owner(owner);
            check.unix(socket.as_fd(), &on_time)
        };
        assert_eq!(strong(peer(7, me()), Ok(Holding::All)), Ok(()));
        assert_eq!(
            strong(peer(8, me()), Ok(Holding::All)),
            Err(Refusal::NotHeld)
        );
        // A listener outside this pid namespace shows as pid 0.
        assert_eq!(
            strong(peer(0, me()), Ok(Holding::All)),
            Err(Refusal::NotHeld)
        );
        assert_eq!(
            strong(peer(7, 4242), Ok(Holding::All)),
            Err(Refusal::Foreign)
        );
        assert_eq!(
            strong(peer(7, me()), Err(io::ErrorKind::PermissionDenied.into())),
            Err(Refusal::Unreadable)
        );
        // Once it exited, the base form decides.
        assert_eq!(strong(peer(8, me()), Ok(Holding::Gone)), Ok(()));
        assert_eq!(
            strong(peer(8, 4242), Ok(Holding::Gone)),
            Err(Refusal::Foreign)
        );
    }

    /// A new directory for one test. `create_dir` fails on a name that
    /// exists (a reused pid's leftover, another test's), so a directory the
    /// test did not create is never used, and never removed.
    fn scratch(name: &str) -> std::path::PathBuf {
        (0..1000)
            .find_map(|attempt| {
                let directory = std::env::temp_dir().join(format!(
                    "foamy-syncthing-{name}-{}-{attempt}",
                    std::process::id()
                ));
                match std::fs::create_dir(&directory) {
                    Ok(()) => Some(directory),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(error) => panic!("{}: {error}", directory.display()),
                }
            })
            .expect("a free scratch directory")
    }

    #[test]
    fn a_scratch_directory_never_replaces_one_that_exists() {
        let first =
            std::env::temp_dir().join(format!("foamy-syncthing-clash-{}-0", std::process::id()));
        let created = std::fs::create_dir(&first).is_ok();
        let marker = first.join("kept");
        if created {
            std::fs::write(&marker, "x").unwrap();
        }
        let directory = scratch("clash");
        assert_ne!(directory, first);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        if created {
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), "x");
            std::fs::remove_dir_all(&first).unwrap();
        }
        std::fs::remove_dir(&directory).unwrap();
    }

    /// A Unix-socket peer like `client::tests::peer`: it answers every
    /// request with `status_ok` and records each request head it reads.
    fn unix_peer(name: &str) -> (std::path::PathBuf, Arc<Mutex<Vec<String>>>) {
        let directory = scratch(&format!("peer-{name}"));
        let path = directory.join("gui.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        // The thread stays blocked in `accept` until the test binary exits.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).into_owned());
                let _ = stream.write_all(status_ok(0, "").as_bytes());
            }
        });
        (path, heads)
    }

    fn unix_client(path: &std::path::Path, check: Arc<Check>) -> Client {
        let address = Address::Unix(path.as_os_str().to_owned());
        Client::new(
            Transport::new(address, None).with_listener_check(check),
            ApiKey::new("listener-Canary-5".into()),
            "http",
            format!("unix://{}", path.display()),
        )
    }

    #[test]
    fn the_key_goes_on_a_unix_socket_only_to_a_proven_peer() {
        let owner = Owner { pid: 7, started: 9 };
        let cases: [(&str, &dyn Fn() -> Check); 3] = [
            ("another user's listener", &|| {
                check(Fake::default().credentials(Ok(Credentials { pid: 7, uid: 4242 })))
            }),
            ("a listener the verified process did not open", &|| {
                let fake = Fake::default().credentials(Ok(Credentials { pid: 8, uid: me() }));
                let check = check(fake.holding(Ok(Holding::All)));
                check.set_owner(owner);
                check
            }),
            ("unreadable credentials", &|| {
                check(Fake::default().credentials(Err(io::ErrorKind::PermissionDenied.into())))
            }),
        ];
        for (index, (name, make)) in cases.into_iter().enumerate() {
            let (path, heads) = unix_peer(&index.to_string());
            let result = unix_client(&path, Arc::new(make())).status();
            let heads = heads.lock().unwrap().clone();
            assert!(
                heads.iter().all(|head| head.is_empty()),
                "{name}: a request went out: {heads:?}"
            );
            let error = result
                .err()
                .unwrap_or_else(|| panic!("{name}: the request succeeded"));
            assert_eq!(
                (error.code, error.message.as_str()),
                (Code::Unverified, "Syncthing endpoint could not be verified"),
                "{name}"
            );
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
        let (path, heads) = unix_peer("fine");
        let fine = check(Fake::default().credentials(Ok(Credentials { pid: 7, uid: me() })));
        assert_eq!(
            unix_client(&path, Arc::new(fine)).status().unwrap().my_id,
            "X"
        );
        assert!(heads.lock().unwrap()[0].contains("X-API-Key: listener-Canary-5\r\n"));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_real_peer_credentials_name_the_process_that_listens() {
        let (path, heads) = unix_peer("real");
        let stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let me = Credentials {
            pid: std::process::id(),
            uid: rustix::process::getuid().as_raw(),
        };
        assert_eq!(System.peer(stream.as_fd()).unwrap(), me);
        drop(stream);
        let owner = owner_of;
        // This process listens: the strong form passes for it, and a
        // request goes out with the key.
        let check = Arc::new(Check::system());
        check.set_owner(owner(me.pid));
        assert_eq!(
            unix_client(&path, Arc::clone(&check))
                .status()
                .unwrap()
                .my_id,
            "X"
        );
        assert!(
            heads
                .lock()
                .unwrap()
                .iter()
                .any(|head| head.contains("listener-Canary-5"))
        );
        // Another live process of this user did not call listen.
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        check.set_owner(owner(other.id()));
        let sent = heads.lock().unwrap().len();
        let error = unix_client(&path, Arc::clone(&check)).status().unwrap_err();
        assert_eq!(error.code, Code::Unverified);
        assert!(
            heads.lock().unwrap()[sent..]
                .iter()
                .all(|head| head.is_empty())
        );
        // Once it exited, the base form decides.
        other.kill().unwrap();
        other.wait().unwrap();
        assert_eq!(unix_client(&path, check).status().unwrap().my_id, "X");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_real_tables_show_the_listener_that_took_the_connection() {
        let me = me();
        let check = Check::system();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let proof = |check: &Check| proofs(check, address)[0].clone();
        let inodes = proof(&check).unwrap();
        assert_eq!(inodes.len(), 1, "{inodes:?}");
        // A connection the listener took, before and after it accepts it.
        let before = check.before(&[address], &on_time);
        let client = TcpStream::connect(address).unwrap();
        let (local, peer) = (client.local_addr().unwrap(), client.peer_addr().unwrap());
        assert_eq!(
            check.proven(local, peer, &before, &on_time),
            Ok(()),
            "not accepted yet"
        );
        let (server, _) = listener.accept().unwrap();
        assert_eq!(
            check.proven(local, peer, &before, &on_time),
            Ok(()),
            "accepted"
        );
        // Its server side is this user's socket in `tcp`.
        let rows = check.read(false, &on_time).unwrap();
        let side = rows
            .iter()
            .find(|row| same(row.local, peer) && same(row.remote, local))
            .unwrap();
        assert_eq!((side.uid, side.state), (me, ESTABLISHED));
        assert_ne!(side.inode, 0);
        drop((client, server));
        // A child that inherited the listener holds it; a bare child holds
        // nothing. (Children: this test process may hold more descriptors
        // than the bound while other tests run.)
        let inherited = rustix::io::dup(&listener).unwrap();
        let mut holder = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        drop(inherited);
        let mut bare = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let (held, empty) = (owner_of(holder.id()), owner_of(bare.id()));
        assert_eq!(System.holds(held, &inodes, &on_time).unwrap(), Holding::All);
        assert_eq!(
            System.holds(empty, &inodes, &on_time).unwrap(),
            Holding::NotAll
        );
        // The same pid with another start time is another process.
        let successor = Owner {
            started: held.started + 1,
            ..held
        };
        assert_eq!(
            System.holds(successor, &inodes, &on_time).unwrap(),
            Holding::Gone
        );
        let strong = Check::system();
        strong.set_owner(empty);
        assert_eq!(proof(&strong), Err(Refusal::NotHeld));
        bare.kill().unwrap();
        bare.wait().unwrap();
        // Once that process is gone, the base form decides.
        assert_eq!(proof(&strong), Ok(inodes.clone()));
        // The strong form over a real connection.
        let check = Arc::new(Check::system());
        check.set_owner(held);
        let accepted = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let _ = stream.write_all(reply("200 OK", "", r#"{"status":"OK"}"#).as_bytes());
            String::from_utf8_lossy(&head).into_owned()
        });
        checked_client(address.port(), check).health().unwrap();
        assert!(
            accepted
                .join()
                .unwrap()
                .starts_with("GET /rest/noauth/health")
        );
        holder.kill().unwrap();
        holder.wait().unwrap();
    }

    #[test]
    fn a_listener_of_the_other_table_proves_nothing_about_a_real_connection() {
        use rustix::net::{AddressFamily, SocketFlags, SocketType, bind, listen, socket_with};

        let socket =
            |family| socket_with(family, SocketType::STREAM, SocketFlags::CLOEXEC, None).unwrap();
        let v6 = socket(AddressFamily::INET6);
        rustix::net::sockopt::set_ipv6_v6only(&v6, true).unwrap();
        // Reserve one port in both families. Only the IPv6 socket listens
        // during the first check; the IPv4 socket starts listening afterward.
        let (v4, port) = (0..64)
            .find_map(|_| {
                let v4 = socket(AddressFamily::INET);
                bind(&v4, &local(0)).unwrap();
                let v4 = TcpListener::from(v4);
                let port = v4.local_addr().unwrap().port();
                match bind(&v6, &SocketAddr::from((Ipv6Addr::UNSPECIFIED, port))) {
                    Ok(()) => Some((v4, port)),
                    Err(rustix::io::Errno::ADDRINUSE) => None,
                    Err(error) => panic!("bind IPv6 test socket: {error}"),
                }
            })
            .expect("a test port available in both families");
        listen(&v6, 8).unwrap();
        let check = Check::system();
        let before = check.before(&[local(port)], &on_time);
        assert!(
            before
                .taken
                .as_ref()
                .is_ok_and(|taken| taken.proofs[0].1[1].is_ok())
        );
        // Another listener (here this user's, standing in for another
        // user's) takes the IPv4 connection and closes.
        listen(&v4, 8).unwrap();
        let client = TcpStream::connect(local(port)).unwrap();
        let (server, _) = v4.accept().unwrap();
        drop(v4);
        let (local_address, peer) = (client.local_addr().unwrap(), client.peer_addr().unwrap());
        assert!(
            check
                .proven(local_address, peer, &before, &on_time)
                .is_err()
        );
        drop((client, server, v6));
    }

    #[test]
    fn a_table_is_read_up_to_its_byte_bound() {
        let directory = scratch("table");
        let path = directory.join("tcp");
        std::fs::write(&path, "x".repeat(MAX_TABLE_BYTES as usize)).unwrap();
        assert_eq!(
            read_table(&path, false, &on_time).unwrap().len() as u64,
            MAX_TABLE_BYTES
        );
        std::fs::write(&path, "x".repeat(MAX_TABLE_BYTES as usize + 1)).unwrap();
        assert_eq!(
            read_table(&path, false, &on_time).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // A missing tcp6 table (a kernel without IPv6) lists nothing.
        assert_eq!(
            read_table(&directory.join("tcp6"), true, &on_time).unwrap(),
            ""
        );
        assert!(read_table(&directory.join("tcp6"), false, &on_time).is_err());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// A reader that gives at most 1000 bytes per read and counts its reads.
    struct Chunks {
        left: usize,
        reads: Arc<AtomicUsize>,
    }

    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let size = buf.len().min(self.left).min(1000);
            buf[..size].fill(b'x');
            self.left -= size;
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(size)
        }
    }

    #[test]
    fn a_table_read_stops_between_chunks_once_late() {
        let reads = Arc::new(AtomicUsize::new(0));
        let table = |late: Late| {
            reads.store(0, Ordering::SeqCst);
            let chunks = Chunks {
                left: 5000,
                reads: Arc::clone(&reads),
            };
            read_bounded(chunks, late).map_err(|error| error.kind())
        };
        assert_eq!(table(&on_time).map(|text| text.len()), Ok(5000));
        // The deadline passes during the first chunk.
        let after_one = || reads.load(Ordering::SeqCst) >= 1;
        assert_eq!(table(&after_one), Err(io::ErrorKind::TimedOut));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    /// A directory standing in for `/proc/<pid>/fd`: `count` links named as
    /// descriptors from 3, the first to `sockets`, the others to a file.
    fn descriptors(
        name: &str,
        count: usize,
        sockets: &[u64],
    ) -> (std::path::PathBuf, rustix::fd::OwnedFd) {
        let directory = scratch(&format!("fd-{name}"));
        for index in 0..count {
            let target = sockets.get(index).map_or_else(
                || "/dev/null".to_string(),
                |inode| format!("socket:[{inode}]"),
            );
            std::os::unix::fs::symlink(target, directory.join((index + 3).to_string())).unwrap();
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let fds = rustix::fs::open(&directory, flags, Mode::empty()).unwrap();
        (directory, fds)
    }

    #[test]
    fn a_process_with_more_descriptors_than_the_bound_is_no_proof() {
        let held = |count: usize, wanted: u64| {
            let (directory, fds) = descriptors(&count.to_string(), count, &[41, 42]);
            let result = scan(&fds, &[wanted], &on_time)
                .map(|slots| slots.is_some())
                .map_err(|error| error.kind());
            std::fs::remove_dir_all(&directory).unwrap();
            result
        };
        assert_eq!(held(8, 42), Ok(true));
        assert_eq!(held(8, 43), Ok(false));
        assert_eq!(held(MAX_DESCRIPTORS, 43), Ok(false));
        assert_eq!(
            held(MAX_DESCRIPTORS + 1, 43),
            Err(io::ErrorKind::FileTooLarge)
        );
    }

    #[test]
    fn a_descriptor_scan_stops_between_entries_once_late() {
        let (directory, fds) = descriptors("late", 8, &[]);
        let checks = AtomicUsize::new(0);
        let after_three = || checks.fetch_add(1, Ordering::SeqCst) >= 3;
        assert_eq!(
            scan(&fds, &[43], &after_three).map_err(|error| error.kind()),
            Err(io::ErrorKind::TimedOut)
        );
        assert_eq!(scan(&fds, &[43], &on_time).map_err(|e| e.kind()), Ok(None));
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
