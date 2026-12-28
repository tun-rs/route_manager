// See https://github.com/johnyburd/net-route/blob/main/src/platform_impl/macos/macos.rs
// https://github.com/freebsd/freebsd-src/blob/main/sbin/route/route.c
// https://github.com/openbsd/src/blob/master/sbin/route/route.c
// https://github.com/NetBSD/src/blob/trunk/sbin/route/route.c

#[cfg(target_os = "macos")]
use crate::RouteKind;
use crate::{Route, RouteChange};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::{io, mem};
#[cfg(any(feature = "async", feature = "async_io"))]
mod async_route;
#[cfg(any(feature = "async", feature = "async_io"))]
pub use async_route::*;
mod bind;
use crate::if_index_to_name;
use bind::*;

/// RouteListener for receiving route change events.
pub struct RouteListener {
    list: VecDeque<RouteChange>,
    route_socket: UnixStream,
    #[cfg(feature = "shutdown")]
    pub(crate) shutdown_handle: crate::RouteListenerShutdown,
}

impl RouteListener {
    /// Creates a new RouteListener.
    pub fn new() -> io::Result<Self> {
        let route_socket = create_route_socket()?;
        #[cfg(feature = "shutdown")]
        route_socket.set_nonblocking(true)?;
        Ok(RouteListener {
            list: Default::default(),
            route_socket,
            #[cfg(feature = "shutdown")]
            shutdown_handle: crate::RouteListenerShutdown::new()?,
        })
    }

    /// Listens for a route change event and returns a RouteChange.
    #[cfg(not(feature = "shutdown"))]
    pub fn listen(&mut self) -> io::Result<RouteChange> {
        if let Some(route) = self.list.pop_front() {
            return Ok(route);
        }
        let mut buf = [0u8; 4096];
        let route_socket = &mut self.route_socket;
        loop {
            let len = route_socket.read(&mut buf)?;

            deserialize_res_change(
                |route| {
                    self.list.push_back(route);
                },
                &buf[..len],
            )?;
            if let Some(route) = self.list.pop_front() {
                return Ok(route);
            }
        }
    }
}

impl AsRawFd for RouteListener {
    fn as_raw_fd(&self) -> RawFd {
        self.route_socket.as_raw_fd()
    }
}

impl RouteListener {
    /// Listens for a route change event and returns a RouteChange.
    #[cfg(feature = "shutdown")]
    pub fn listen(&mut self) -> io::Result<RouteChange> {
        if let Some(route) = self.list.pop_front() {
            return Ok(route);
        }
        let mut buf = [0u8; 4096];
        loop {
            self.wait()?;
            let len = match self.route_socket.read(&mut buf) {
                Ok(list) => list,
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e),
            };
            deserialize_res_change(
                |route| {
                    self.list.push_back(route);
                },
                &buf[..len],
            )?;
            if let Some(route) = self.list.pop_front() {
                return Ok(route);
            }
        }
    }
}

/// RouteManager is used for managing routes (adding, deleting, and listing).
pub struct RouteManager {
    _private: std::marker::PhantomData<()>,
}

impl RouteManager {
    /// Creates a new RouteManager.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            _private: std::marker::PhantomData,
        })
    }
    /// Returns a new instance of RouteListener.
    pub fn listener() -> io::Result<RouteListener> {
        RouteListener::new()
    }
    /// Lists all current routes.
    pub fn list(&mut self) -> io::Result<Vec<Route>> {
        list_routes()
    }
    /// Adds a new route.
    pub fn add(&mut self, route: &Route) -> io::Result<()> {
        add_route(route)
    }
    /// Deletes an existing route.
    pub fn delete(&mut self, route: &Route) -> io::Result<()> {
        delete_route(route)
    }
}

fn try_get_msg_buf() -> io::Result<Vec<u8>> {
    // see: https://github.com/golang/net/blob/ec05fdcd71141c885f3fb84c41d1c692f094ccbe/route/route.go#L126
    dump_with(|buf| {
        let mut mib: [u32; 6] = [0; 6];
        mib[0] = CTL_NET;
        mib[1] = AF_ROUTE;
        mib[2] = 0;
        mib[3] = 0; // family: ipv4 & ipv6
        mib[4] = NET_RT_DUMP;
        // mib[5] flags: 0
        let (ptr, mut len) = match buf {
            Some(buf) => (buf.as_mut_ptr(), buf.len()),
            None => (std::ptr::null_mut(), 0),
        };
        if unsafe {
            sysctl(
                &mut mib as *mut _ as *mut _,
                6,
                ptr as _,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(len)
    })
}

/// One dump of the routing table through `call`, the two-step `sysctl`:
/// `call(None)` answers how many bytes the dump needs, and `call(Some(buf))`
/// writes the dump into `buf` and answers how many bytes it wrote.
///
/// The table can change between the two steps:
///
/// - When it shrank, the second step writes less than the first asked for,
///   and only what it wrote is kept: the rest of the buffer is zeros, which
///   no routing message parses as.
/// - When it grew, a kernel either fails the second step with `ENOMEM`
///   (macOS) or answers success with the last message cut short where the
///   buffer ended (FreeBSD: its route dump drops the copy's `ENOMEM`). The
///   buffer is given room to grow, so a dump that fills it to the last byte
///   is one that may have been cut, and like `ENOMEM` it starts the dump
///   over, a few times before `ENOMEM` stands.
/// - When the second step writes nothing after the first asked for bytes, the
///   dump is started over the same way: FreeBSD answers so when it cannot
///   wire the buffer.
///
/// Any other error is returned at once.
fn dump_with(mut call: impl FnMut(Option<&mut [u8]>) -> io::Result<usize>) -> io::Result<Vec<u8>> {
    const MAX_TRIES: usize = 3;

    let mut tries = 0;
    loop {
        tries += 1;
        let needed = call(None)?;
        if needed == 0 {
            return Ok(Vec::new());
        }
        let room = needed + needed / 4 + 1024;
        let mut msgs_buf: Vec<u8> = vec![0; room];
        let outgrown = match call(Some(&mut msgs_buf)) {
            // Nothing written after a size that needed bytes is not an empty
            // table: FreeBSD answers so when it cannot wire the buffer
            // (`vm.max_user_wired`), turning its own ENOMEM into success. A
            // table that did empty answers the next size query with 0.
            Ok(0) => io::Error::from_raw_os_error(libc::ENOMEM),
            Ok(written) if written < room => {
                msgs_buf.truncate(written);
                return Ok(msgs_buf);
            }
            Ok(_) => io::Error::from_raw_os_error(libc::ENOMEM),
            Err(e) if e.raw_os_error() == Some(libc::ENOMEM) => e,
            Err(e) => return Err(e),
        };
        if tries == MAX_TRIES {
            return Err(outgrown);
        }
    }
}

fn list_routes() -> io::Result<Vec<Route>> {
    let msgs_buf = try_get_msg_buf()?;

    let mut routes = vec![];
    deserialize_res(
        |rtm_type, route| {
            if rtm_type == RTM_GET {
                routes.push(route);
            }
        },
        &msgs_buf,
    )?;
    Ok(routes)
}

fn add_route(route: &Route) -> io::Result<()> {
    add_or_del_route(route, RTM_ADD as u8)
}
fn delete_route(route: &Route) -> io::Result<()> {
    add_or_del_route(route, RTM_DELETE as u8)
}

fn add_or_del_route_req(route: &Route, rtm_type: u8) -> io::Result<m_rtmsg> {
    let mut rtm_flags = RTF_STATIC | RTF_UP;

    if route.gateway.is_some() {
        rtm_flags |= RTF_GATEWAY;
    }

    if (route.destination.is_ipv4() && route.prefix == 32)
        || (route.destination.is_ipv6() && route.prefix == 128)
    {
        rtm_flags |= RTF_HOST;
    }

    #[cfg(target_os = "macos")]
    if route.if_scope {
        rtm_flags |= RTF_IFSCOPE;
    }

    // Non-unicast routes are added unscoped
    #[cfg(target_os = "macos")]
    if rtm_type == RTM_ADD as u8 && route.kind != RouteKind::Unicast && route.if_scope {
        return Err(io::Error::other("only unicast routes can use if_scope"));
    }

    #[cfg(target_os = "macos")]
    match route.kind {
        RouteKind::Unicast => {}
        RouteKind::Unreachable => rtm_flags |= RTF_REJECT,
        RouteKind::Blackhole => rtm_flags |= RTF_BLACKHOLE,
    }

    let mut rtm_addrs = RTA_DST | RTA_NETMASK;
    if rtm_type == RTM_ADD as u8 || route.gateway.is_some() {
        rtm_addrs |= RTA_GATEWAY;
    }
    #[cfg(target_os = "netbsd")]
    if route.if_index.is_some() || route.if_name.is_some() {
        rtm_addrs |= RTA_IFP;
    }
    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    if route.pref_source.is_some() {
        rtm_addrs |= RTA_IFA;
    }
    // See lo0's address in route_to_m_rtmsg
    #[cfg(target_os = "macos")]
    if rtm_type == RTM_ADD as u8 && route.kind != RouteKind::Unicast && route.gateway.is_none() {
        rtm_addrs |= RTA_IFA;
    }
    let mut rtmsg: m_rtmsg = route_to_m_rtmsg(rtm_type, route)?;

    rtmsg.hdr.rtm_addrs = rtm_addrs as i32;
    rtmsg.hdr.rtm_seq = 1;
    rtmsg.hdr.rtm_flags = rtm_flags as i32;
    rtmsg.hdr.rtm_type = rtm_type;
    rtmsg.hdr.rtm_version = RTM_VERSION as u8;
    Ok(rtmsg)
}

fn add_or_del_route(route: &Route, rtm_type: u8) -> io::Result<()> {
    let rtmsg = add_or_del_route_req(route, rtm_type)?;
    let fd = unsafe { socket(PF_ROUTE as i32, SOCK_RAW as i32, AF_UNSPEC as i32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut route_fd = unsafe { UnixStream::from_raw_fd(fd) };

    route_fd.write_all(rtmsg.slice())?;

    let mut buf = [0u8; std::mem::size_of::<m_rtmsg>()];

    let len = route_fd.read(&mut buf)?;
    deserialize_res(|_, _| {}, &buf[..len])?;

    Ok(())
}

fn route_to_m_rtmsg(_rtm_type: u8, value: &Route) -> io::Result<m_rtmsg> {
    value.check()?;
    let mut rtmsg = m_rtmsg {
        hdr: rt_msghdr::default(),
        attrs: [0u8; 512],
    };
    let if_index = value.get_index();
    // The loopback driver is what refuses traffic for reject and blackhole
    // routes, so without a gateway they are added through lo0. A loopback
    // gateway binds the route to lo0 by itself.
    #[cfg(target_os = "macos")]
    let if_index = if _rtm_type == RTM_ADD as u8
        && value.kind != RouteKind::Unicast
        && value.gateway.is_none()
    {
        Some(crate::if_name_to_index("lo0")?)
    } else {
        if_index
    };
    let mut attr_offset = put_ip_addr(0, &mut rtmsg, value.destination)?;

    if let Some(gateway) = value.gateway {
        attr_offset = put_ip_addr(attr_offset, &mut rtmsg, gateway)?;
    }

    if _rtm_type == RTM_ADD as u8 && value.gateway.is_none() {
        if let Some(if_index) = if_index {
            attr_offset = put_ifa_addr(attr_offset, &mut rtmsg, if_index)?;
        }
    }

    attr_offset = put_ip_addr(attr_offset, &mut rtmsg, value.mask())?;

    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    if let Some(source_addr) = value.pref_source {
        attr_offset = put_ip_addr(attr_offset, &mut rtmsg, source_addr)?;
    }

    // The kernel binds a host route to the peer of a point-to-point interface
    // to that interface, where nothing refuses the traffic. Naming lo0's
    // address (RTA_IFA, like `route add -ifa`) binds it to lo0 again.
    #[cfg(target_os = "macos")]
    if _rtm_type == RTM_ADD as u8 && value.kind != RouteKind::Unicast && value.gateway.is_none() {
        let lo0_addr = match value.destination {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        };
        attr_offset = put_ip_addr(attr_offset, &mut rtmsg, lo0_addr)?;
    }

    if let Some(if_index) = if_index {
        attr_offset = put_ifa_addr(attr_offset, &mut rtmsg, if_index)?;
    }

    let msg_len = std::mem::size_of::<rt_msghdr>() + attr_offset;
    // Only OpenBSD uses rtm_hdrlen field in the rt_msghdr structure
    // NetBSD, FreeBSD and macOS only use rtm_msglen
    #[cfg(target_os = "openbsd")]
    {
        rtmsg.hdr.rtm_hdrlen = std::mem::size_of::<rt_msghdr>() as u16;
    }
    #[cfg(target_os = "macos")]
    if value.if_scope {
        if let Some(idx) = if_index {
            rtmsg.hdr.rtm_index = idx as u_short;
        }
    }
    rtmsg.hdr.rtm_msglen = msg_len as u16;
    Ok(rtmsg)
}

fn put_ifa_addr(mut attr_offset: usize, rtmsg: &mut m_rtmsg, if_index: u32) -> io::Result<usize> {
    let sdl_len = std::mem::size_of::<sockaddr_dl>();
    let sa_dl = sockaddr_dl {
        sdl_len: sdl_len as u8,
        sdl_family: AF_LINK as u8,
        sdl_index: if_index as u16,
        ..Default::default()
    };

    let sa_ptr = &sa_dl as *const sockaddr_dl as *const u8;
    let sa_bytes = unsafe { std::slice::from_raw_parts(sa_ptr, sdl_len) };
    rtmsg.attrs[attr_offset..attr_offset + sdl_len].copy_from_slice(sa_bytes);

    attr_offset += sa_size(sdl_len);
    Ok(attr_offset)
}

fn put_ip_addr(mut attr_offset: usize, rtmsg: &mut m_rtmsg, addr: IpAddr) -> io::Result<usize> {
    match addr {
        IpAddr::V4(addr) => {
            let sa_len = std::mem::size_of::<sockaddr_in>();
            let sa_in: sockaddr_in = addr.into();

            let sa_ptr = &sa_in as *const sockaddr_in as *const u8;
            let sa_bytes = unsafe { std::slice::from_raw_parts(sa_ptr, sa_len) };
            rtmsg.attrs[attr_offset..attr_offset + sa_len].copy_from_slice(sa_bytes);

            attr_offset += sa_size(sa_len);
        }
        IpAddr::V6(addr) => {
            let sa_len = std::mem::size_of::<sockaddr_in6>();
            let sa_in: sockaddr_in6 = addr.into();

            let sa_ptr = &sa_in as *const sockaddr_in6 as *const u8;
            let sa_bytes = unsafe { std::slice::from_raw_parts(sa_ptr, sa_len) };
            rtmsg.attrs[attr_offset..attr_offset + sa_len].copy_from_slice(sa_bytes);

            attr_offset += sa_size(sa_len);
        }
    }
    Ok(attr_offset)
}

#[cfg(target_os = "macos")]
fn sa_size(len: usize) -> usize {
    len
}

// NetBSD uses the same socket address alignment as FreeBSD and OpenBSD
#[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
fn sa_size(sa_len: usize) -> usize {
    // See https://github.com/freebsd/freebsd-src/blob/7e51bc6cdd5c317109e25b0b64230d00d68dceb3/contrib/bsnmp/lib/support.h#L89
    // NetBSD follows the same alignment rules as FreeBSD and OpenBSD
    if sa_len == 0 {
        return std::mem::size_of::<libc::c_long>();
    }
    1 + ((sa_len - 1) | (std::mem::size_of::<libc::c_long>() - 1))
}

fn deserialize_res_change<F: FnMut(RouteChange)>(mut add_fn: F, msgs_buf: &[u8]) -> io::Result<()> {
    // A listener also sees other processes' failed requests; those are not
    // errors of ours, so skip them rather than fail the listener.
    parse_route_msgs(
        |rtm_type, route| {
            let route = match rtm_type {
                RTM_ADD => RouteChange::Add(route),
                RTM_DELETE => RouteChange::Delete(route),
                RTM_CHANGE => RouteChange::Change(route),
                _ => return,
            };
            add_fn(route);
        },
        msgs_buf,
        true,
    )
}

fn deserialize_res<F: FnMut(u32, Route)>(add_fn: F, msgs_buf: &[u8]) -> io::Result<()> {
    parse_route_msgs(add_fn, msgs_buf, false)
}

fn parse_route_msgs<F: FnMut(u32, Route)>(
    mut add_fn: F,
    msgs_buf: &[u8],
    skip_failed: bool,
) -> io::Result<()> {
    let mut offset = 0;
    while offset < msgs_buf.len() {
        let buf = &msgs_buf[offset..];
        // Routing socket messages share only this four-byte prefix. Interface
        // notifications have a different header: on macOS, ifi_mtu occupies
        // the same offset as rt_msghdr::rtm_errno.
        if buf.len() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated routing message prefix",
            ));
        }
        let msg_len = u16::from_ne_bytes([buf[0], buf[1]]) as usize;
        if msg_len < 4 || msg_len > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid routing message length",
            ));
        }
        offset += msg_len;
        if buf[2] as u32 != RTM_VERSION {
            continue;
        }
        // The routing socket also carries interface and address messages,
        // each with its own and shorter header, so the type decides before
        // the route header's length is checked.
        if !matches!(buf[3] as u32, RTM_ADD | RTM_DELETE | RTM_CHANGE | RTM_GET) {
            continue;
        }
        if msg_len < std::mem::size_of::<rt_msghdr>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated route header",
            ));
        }
        // The socket buffer (and individual messages) need not be aligned.
        let rt_hdr = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<rt_msghdr>()) };
        #[cfg(target_os = "openbsd")]
        if (rt_hdr.rtm_flags as u32 & (RTF_GATEWAY | RTF_STATIC | RTF_LLINFO)) == 0 {
            continue;
        }
        #[cfg(any(target_os = "openbsd", target_os = "netbsd"))]
        if (rt_hdr.rtm_flags as u32 & (RTF_LOCAL | RTF_BROADCAST)) != 0 {
            continue;
        }

        // NetBSD has slightly different route filtering logic
        #[cfg(target_os = "netbsd")]
        if (rt_hdr.rtm_flags as u32 & (RTF_GATEWAY | RTF_STATIC)) == 0 {
            continue;
        }

        if rt_hdr.rtm_errno != 0 {
            if skip_failed {
                continue;
            }
            return Err(io::Error::from_raw_os_error(rt_hdr.rtm_errno));
        }

        #[cfg(target_os = "macos")]
        if rt_hdr.rtm_flags as u32 & RTF_WASCLONED != 0 {
            continue;
        }

        let rt_msg = &buf[std::mem::size_of::<rt_msghdr>()..msg_len];

        if let Some(route) = message_to_route(&rt_hdr, rt_msg) {
            add_fn(rt_hdr.rtm_type as u32, route);
        }
    }
    Ok(())
}

fn message_to_route(hdr: &rt_msghdr, msg: &[u8]) -> Option<Route> {
    let mut gateway = None;

    // check if message has no destination
    if hdr.rtm_addrs & (1 << RTAX_DST) == 0 {
        return None;
    }

    // The body of the route message (msg) is a list of `struct sockaddr`. However, thanks to v6,
    // the size varies

    // See https://opensource.apple.com/source/network_cmds/network_cmds-606.40.2/netstat.tproj/route.c.auto.html,
    // function `get_rtaddrs()`
    let mut route_addresses = [None; RTAX_MAX as usize];
    let mut cur_pos = 0;
    let mut netmask_raw: Option<&[u8]> = None;
    for (idx, item) in route_addresses
        .iter_mut()
        .enumerate()
        .take(RTAX_MAX as usize)
    {
        if hdr.rtm_addrs & (1 << idx) != 0 {
            let buf = match msg.get(cur_pos..) {
                Some(buf) if !buf.is_empty() => buf,
                _ => break,
            };
            let sa_len = buf[0] as usize;
            if idx == RTAX_NETMASK as usize {
                // Netmasks are truncated to their significant bytes, so they can be
                // shorter than a full sockaddr; keep only the bytes actually present.
                netmask_raw = Some(&buf[..sa_len.min(buf.len())]);
            } else if buf.len() >= std::mem::size_of::<sockaddr>() && buf.len() >= sa_len {
                *item = Some(unsafe { &*(buf.as_ptr() as *const sockaddr) });
            }

            // NetBSD uses the same alignment as FreeBSD and OpenBSD
            #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
            {
                cur_pos += sa_size(sa_len);
            }
            #[cfg(target_os = "macos")]
            {
                // see ROUNDUP() macro in the route.c file linked above.
                // The len needs to be a multiple of 4bytes
                let aligned_len = if sa_len == 0 {
                    4
                } else {
                    ((sa_len - 1) | 0x3) + 1
                };
                cur_pos += aligned_len;
            }
        }
    }

    let destination = sa_to_ip(route_addresses[RTAX_DST as usize]?)?;
    let mut prefix = match destination {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };

    // check if message has a gateway
    if hdr.rtm_addrs & (1 << RTAX_GATEWAY) != 0 {
        let gw_sa = route_addresses[RTAX_GATEWAY as usize]?;
        gateway = sa_to_ip(gw_sa);
        if let Some(IpAddr::V6(v6gw)) = gateway {
            // unicast link local start with FE80::
            let is_unicast_ll = v6gw.segments()[0] == 0xfe80;
            // v6 multicast starts with FF
            let is_multicast = v6gw.octets()[0] == 0xff;
            // lower 4 bit of byte1 encode the multicast scope
            let multicast_scope = v6gw.octets()[1] & 0x0f;
            // scope 1 is interface/node-local. scope 2 is link-local
            // RFC4291, Sec. 2.7 for the gory details
            if is_unicast_ll || (is_multicast && (multicast_scope == 1 || multicast_scope == 2)) {
                // how fun. So it looks like some kernels encode the scope_id of the v6 address in
                // byte 2 & 3 of the gateway IP, if it's unicast link_local, or multicast with interface-local
                // or link-local scope. So we need to set these two bytes to 0 to turn it into the
                // real gateway address
                // Logic again taken from route.c (see link above), function `p_sockaddr()`
                let segs = v6gw.segments();
                gateway = Some(IpAddr::V6(Ipv6Addr::new(
                    segs[0], 0, segs[2], segs[3], segs[4], segs[5], segs[6], segs[7],
                )))
            }
        }
    }

    // check if message has netmask
    if hdr.rtm_addrs & (1 << RTAX_NETMASK) != 0 {
        // A missing/zero-length netmask encodes a 0 prefixlen. Truncated bytes are zeros.
        let raw = netmask_raw.unwrap_or(&[]);
        let mut mask = [0u8; 16];
        match destination {
            IpAddr::V4(_) => {
                // sockaddr_in: sin_addr is at offset 4
                if raw.len() > 4 {
                    let n = (raw.len() - 4).min(4);
                    mask[..n].copy_from_slice(&raw[4..4 + n]);
                }
                prefix =
                    u32::from_be_bytes([mask[0], mask[1], mask[2], mask[3]]).leading_ones() as u8;
            }
            IpAddr::V6(_) => {
                // sockaddr_in6: sin6_addr is at offset 8
                if raw.len() > 8 {
                    let n = (raw.len() - 8).min(16);
                    mask[..n].copy_from_slice(&raw[8..8 + n]);
                }
                prefix = u128::from_be_bytes(mask).leading_ones() as u8;
            }
        }
    }
    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    let mut pref_source = None;
    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    if hdr.rtm_addrs & (1 << RTAX_IFA) != 0 {
        if let Some(ifa_sa) = route_addresses[RTAX_IFA as usize] {
            pref_source = sa_to_ip(ifa_sa);
        }
    }

    #[cfg(target_os = "macos")]
    let if_scope = hdr.rtm_flags as u32 & RTF_IFSCOPE != 0;

    // The loopback driver checks for blackhole before reject
    #[cfg(target_os = "macos")]
    let kind = if hdr.rtm_flags as u32 & RTF_BLACKHOLE != 0 {
        RouteKind::Blackhole
    } else if hdr.rtm_flags as u32 & RTF_REJECT != 0 {
        RouteKind::Unreachable
    } else {
        RouteKind::Unicast
    };

    Some(Route {
        destination,
        prefix,
        gateway,
        #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
        pref_source,
        if_name: if_index_to_name(hdr.rtm_index as u32).ok(),
        if_index: Some(hdr.rtm_index as u32),
        #[cfg(target_os = "macos")]
        if_scope,
        #[cfg(target_os = "macos")]
        kind,
    })
}

#[repr(C)]
#[derive(Clone, Copy)]
#[allow(non_camel_case_types)]
struct m_rtmsg {
    hdr: rt_msghdr,
    attrs: [u8; 512],
}

impl m_rtmsg {
    pub(crate) fn slice(&self) -> &[u8] {
        let slice = {
            let ptr = self as *const m_rtmsg as *const u8;
            let len = self.hdr.rtm_msglen as usize;
            unsafe { std::slice::from_raw_parts(ptr, len) }
        };
        slice
    }
}

impl Default for sockaddr_dl {
    fn default() -> Self {
        let mut sdl: sockaddr_dl = unsafe { mem::zeroed() };
        sdl.sdl_len = std::mem::size_of::<Self>() as u8;
        sdl.sdl_family = AF_LINK as u8;
        sdl
    }
}

impl Default for rt_metrics {
    fn default() -> Self {
        unsafe { mem::zeroed() }
    }
}

impl Default for rt_msghdr {
    fn default() -> Self {
        unsafe { mem::zeroed() }
    }
}

fn sa_to_ip(sa: &sockaddr) -> Option<IpAddr> {
    match sa.sa_family as u32 {
        AF_INET => {
            assert!(sa.sa_len as usize >= std::mem::size_of::<sockaddr_in>());
            let inet: &sockaddr_in = unsafe { std::mem::transmute(sa) };
            let octets: [u8; 4] = inet.sin_addr.s_addr.to_ne_bytes();
            Some(IpAddr::from(octets))
        }
        AF_INET6 => {
            assert!(sa.sa_len as usize >= std::mem::size_of::<sockaddr_in6>());
            let inet6: &sockaddr_in6 = unsafe { mem::transmute(sa) };
            let octets: [u8; 16] = unsafe { inet6.sin6_addr.__u6_addr.__u6_addr8 };
            Some(IpAddr::from(octets))
        }
        AF_LINK => None,
        _ => None,
    }
}

impl From<Ipv4Addr> for sockaddr_in {
    fn from(ip: Ipv4Addr) -> Self {
        let sa_len = std::mem::size_of::<sockaddr_in>();
        sockaddr_in {
            sin_len: sa_len as u8,
            sin_family: AF_INET as u8,
            sin_port: 0,
            sin_addr: in_addr {
                s_addr: u32::from_ne_bytes(ip.octets()),
            },
            sin_zero: [0; 8],
        }
    }
}

impl From<Ipv6Addr> for sockaddr_in6 {
    fn from(ip: Ipv6Addr) -> Self {
        let sa_len = std::mem::size_of::<sockaddr_in6>();
        sockaddr_in6 {
            sin6_len: sa_len as u8,
            sin6_family: AF_INET6 as u8,
            sin6_port: 0,
            sin6_flowinfo: 0,
            sin6_addr: in6_addr {
                __u6_addr: unsafe {
                    mem::transmute::<[u8; 16], in6_addr__bindgen_ty_1>(ip.octets())
                },
            },
            sin6_scope_id: 0,
        }
    }
}

fn create_route_socket() -> io::Result<UnixStream> {
    let fd = unsafe { socket(PF_ROUTE as i32, SOCK_RAW as i32, AF_UNSPEC as i32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let route_fd = unsafe { UnixStream::from_raw_fd(fd) };
    Ok(route_fd)
}

#[cfg(test)]
mod route_socket_tests {
    use super::*;

    /// A routing-socket message of another kind, with only the length,
    /// version and type every routing message starts with.
    fn other_message(len: usize, rtm_type: u32) -> Vec<u8> {
        let mut bytes = vec![0; len];
        bytes[..2].copy_from_slice(&(len as u16).to_ne_bytes());
        bytes[2] = RTM_VERSION as u8;
        bytes[3] = rtm_type as u8;
        bytes
    }

    /// A whole route add message, as the kernel echoes one to listeners.
    fn route_add() -> Vec<u8> {
        let route = Route::new("198.51.100.0".parse().unwrap(), 24)
            .with_gateway("192.0.2.1".parse().unwrap());
        add_or_del_route_req(&route, RTM_ADD as u8)
            .unwrap()
            .slice()
            .to_vec()
    }

    /// The routes the listener's decoder reports as added.
    fn added(bytes: &[u8]) -> io::Result<Vec<String>> {
        let mut added = Vec::new();
        deserialize_res_change(
            |change| {
                if let RouteChange::Add(route) = change {
                    added.push(format!("{}/{}", route.destination(), route.prefix()));
                }
            },
            bytes,
        )?;
        Ok(added)
    }

    /// `message` as the kernel reports it to every routing socket when the
    /// request failed with `errno`.
    fn failed(mut message: Vec<u8>, errno: i32) -> Vec<u8> {
        let offset = std::mem::offset_of!(rt_msghdr, rtm_errno);
        message[offset..offset + 4].copy_from_slice(&errno.to_ne_bytes());
        message
    }

    #[test]
    fn another_process_failed_request_is_skipped() {
        let mut bytes = failed(route_add(), libc::EEXIST);
        bytes.extend(route_add());
        assert_eq!(added(&bytes).unwrap(), ["198.51.100.0/24"]);
    }

    #[test]
    fn a_failed_reply_is_still_an_error() {
        let err = deserialize_res(|_, _| {}, &failed(route_add(), libc::EEXIST)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST));
    }

    #[test]
    fn an_address_message_is_skipped() {
        let mut bytes = other_message(20, RTM_NEWADDR);
        bytes.extend(route_add());
        assert_eq!(added(&bytes).unwrap(), ["198.51.100.0/24"]);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn an_interface_announcement_is_skipped() {
        let mut bytes = other_message(24, RTM_IFANNOUNCE);
        bytes.extend(route_add());
        assert_eq!(added(&bytes).unwrap(), ["198.51.100.0/24"]);
    }

    #[test]
    fn a_route_message_shorter_than_its_header_still_fails() {
        let error = added(&other_message(20, RTM_ADD)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "truncated route header");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    const REJECT_KINDS: [(RouteKind, u32); 2] = [
        (RouteKind::Unreachable, RTF_REJECT),
        (RouteKind::Blackhole, RTF_BLACKHOLE),
    ];

    /// A socket address in a route message.
    #[derive(Debug, PartialEq)]
    enum Addr {
        Ip(IpAddr),
        Link(u32),
    }

    fn ip(addr: &str) -> Addr {
        Addr::Ip(addr.parse().unwrap())
    }

    fn v4_route() -> Route {
        Route::new("198.51.100.0".parse().unwrap(), 24)
    }

    fn v6_route() -> Route {
        Route::new("::".parse().unwrap(), 1)
    }

    fn lo0_index() -> u32 {
        unsafe { libc::if_nametoindex(c"lo0".as_ptr()) }
    }

    /// An interface other than lo0.
    fn other_if_index() -> u32 {
        (1..256)
            .find(|&i| i != lo0_index() && crate::if_index_to_name(i).is_ok())
            .expect("no interface besides lo0")
    }

    fn req(route: &Route, rtm_type: u32) -> m_rtmsg {
        add_or_del_route_req(route, rtm_type as u8).unwrap()
    }

    /// The socket addresses that `rtm_addrs` says the message carries,
    /// decoded by hand the way the kernel reads them.
    fn addrs(msg: &m_rtmsg) -> Vec<Addr> {
        let body = &msg.slice()[mem::size_of::<rt_msghdr>()..];
        let mut addrs = vec![];
        let mut pos = 0;
        for _ in 0..msg.hdr.rtm_addrs.count_ones() {
            assert!(pos < body.len(), "rtm_addrs lists a missing address");
            let sa = &body[pos..pos + body[pos] as usize];
            addrs.push(match sa[1] as u32 {
                AF_INET => Addr::Ip(IpAddr::from(<[u8; 4]>::try_from(&sa[4..8]).unwrap())),
                AF_INET6 => Addr::Ip(IpAddr::from(<[u8; 16]>::try_from(&sa[8..24]).unwrap())),
                AF_LINK => Addr::Link(u16::from_ne_bytes([sa[2], sa[3]]) as u32),
                family => panic!("unexpected address family {family}"),
            });
            pos += sa.len();
        }
        addrs
    }

    /// Parses a route the way the kernel reports one on lo0, with the given
    /// flags and gateway (a link address for lo0 when `None`).
    fn parse(flags: u32, gateway: Option<&str>) -> Route {
        parse_on(lo0_index(), flags, gateway)
    }

    /// Like [`parse`], for a route on the interface `if_index`.
    fn parse_on(if_index: u32, flags: u32, gateway: Option<&str>) -> Route {
        let mut msg = m_rtmsg {
            hdr: rt_msghdr::default(),
            attrs: [0u8; 512],
        };
        let mut offset = put_ip_addr(0, &mut msg, "198.51.100.0".parse().unwrap()).unwrap();
        offset = match gateway {
            Some(gateway) => put_ip_addr(offset, &mut msg, gateway.parse().unwrap()),
            None => put_ifa_addr(offset, &mut msg, if_index),
        }
        .unwrap();
        offset = put_ip_addr(offset, &mut msg, "255.255.255.0".parse().unwrap()).unwrap();
        msg.hdr.rtm_addrs = (RTA_DST | RTA_GATEWAY | RTA_NETMASK) as i32;
        msg.hdr.rtm_flags = flags as i32;
        msg.hdr.rtm_index = if_index as u_short;
        message_to_route(&msg.hdr, &msg.attrs[..offset]).unwrap()
    }

    #[test]
    fn unicast_messages_unchanged() {
        let route = v4_route().with_gateway("192.0.2.1".parse().unwrap());
        assert_eq!(route.kind(), RouteKind::Unicast);
        let msg = req(&route, RTM_ADD);
        assert_eq!(msg.hdr.rtm_flags as u32, RTF_STATIC | RTF_UP | RTF_GATEWAY);
        assert_eq!(
            addrs(&msg),
            vec![ip("198.51.100.0"), ip("192.0.2.1"), ip("255.255.255.0")]
        );

        let other = other_if_index();
        let msg = req(&v6_route().with_if_index(other), RTM_ADD);
        assert_eq!(msg.hdr.rtm_flags as u32, RTF_STATIC | RTF_UP);
        assert_eq!(addrs(&msg), vec![ip("::"), Addr::Link(other), ip("8000::")]);
    }

    #[test]
    fn kind_sets_route_flag() {
        for (kind, flag) in REJECT_KINDS {
            for route in [v4_route(), v6_route()] {
                for rtm_type in [RTM_ADD, RTM_DELETE] {
                    let msg = req(&route.clone().with_kind(kind), rtm_type);
                    assert_eq!(
                        msg.hdr.rtm_flags as u32,
                        RTF_STATIC | RTF_UP | flag,
                        "{kind:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn non_unicast_add_points_at_lo0() {
        let lo0 = lo0_index();
        for (kind, _) in REJECT_KINDS {
            for (route, mask, lo0_addr) in [
                (v4_route(), "255.255.255.0", "127.0.0.1"),
                (v6_route(), "8000::", "::1"),
            ] {
                for route in [
                    route.clone(),
                    route.clone().with_if_index(other_if_index()),
                    route.with_if_name("lo0".to_string()),
                ] {
                    let route = route.with_kind(kind);
                    let msg = req(&route, RTM_ADD);
                    assert_eq!(
                        msg.hdr.rtm_addrs as u32,
                        RTA_DST | RTA_GATEWAY | RTA_NETMASK | RTA_IFA
                    );
                    assert_eq!(
                        addrs(&msg),
                        vec![
                            Addr::Ip(route.destination),
                            Addr::Link(lo0),
                            ip(mask),
                            ip(lo0_addr)
                        ],
                        "{route}"
                    );
                    assert_eq!(msg.hdr.rtm_index, 0);
                }
            }
        }
    }

    /// The kernel binds a host route to the peer of a point-to-point interface
    /// to that interface unless the message names lo0's address.
    #[test]
    fn non_unicast_host_add_names_lo0_address() {
        let lo0 = lo0_index();
        for (kind, flag) in REJECT_KINDS {
            for (dst, prefix, mask, lo0_addr) in [
                ("198.51.100.7", 32, "255.255.255.255", "127.0.0.1"),
                (
                    "2001:db8::7",
                    128,
                    "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                    "::1",
                ),
            ] {
                let route = Route::new(dst.parse().unwrap(), prefix).with_kind(kind);
                let msg = req(&route, RTM_ADD);
                assert_eq!(
                    msg.hdr.rtm_flags as u32,
                    RTF_STATIC | RTF_UP | RTF_HOST | flag,
                    "{route}"
                );
                assert_eq!(
                    addrs(&msg),
                    vec![ip(dst), Addr::Link(lo0), ip(mask), ip(lo0_addr)],
                    "{route}"
                );
            }
        }
    }

    #[test]
    fn only_non_unicast_add_names_an_interface_address() {
        let msg = req(&v4_route().with_if_name("lo0".to_string()), RTM_ADD);
        assert_eq!(
            msg.hdr.rtm_addrs as u32,
            RTA_DST | RTA_GATEWAY | RTA_NETMASK
        );
        for (kind, _) in REJECT_KINDS {
            let msg = req(&v4_route().with_kind(kind), RTM_DELETE);
            assert_eq!(msg.hdr.rtm_addrs as u32, RTA_DST | RTA_NETMASK);
        }
    }

    #[test]
    fn check_accepts_gateway_on_non_unicast() {
        for (kind, _) in REJECT_KINDS {
            for (route, gateway, other_family) in [
                (v4_route(), "127.0.0.1", "::1"),
                (v6_route(), "::1", "127.0.0.1"),
            ] {
                let route = route.with_kind(kind);
                let with_gateway = route.clone().with_gateway(gateway.parse().unwrap());
                with_gateway.check().unwrap();
                add_or_del_route_req(&with_gateway, RTM_ADD as u8).unwrap();

                let mismatched = route.with_gateway(other_family.parse().unwrap());
                let err = mismatched.check().unwrap_err();
                assert_eq!(err.to_string(), "gateway error");
            }
        }
    }

    /// With a gateway, a non-unicast route is added like a unicast gateway
    /// route plus the kind flag, as by `route add <net> ::1 -reject`.
    #[test]
    fn non_unicast_gateway_add_is_a_gateway_route() {
        for (kind, flag) in REJECT_KINDS {
            for (route, gateway, mask) in [
                (v4_route(), "127.0.0.1", "255.255.255.0"),
                (v6_route(), "::1", "8000::"),
            ] {
                let route = route.with_gateway(gateway.parse().unwrap());
                for unicast in [route.clone(), route.with_if_index(other_if_index())] {
                    let route = unicast.clone().with_kind(kind);
                    let msg = req(&route, RTM_ADD);
                    assert_eq!(
                        msg.hdr.rtm_flags as u32,
                        RTF_STATIC | RTF_UP | RTF_GATEWAY | flag,
                        "{route}"
                    );
                    assert_eq!(
                        msg.hdr.rtm_addrs as u32,
                        RTA_DST | RTA_GATEWAY | RTA_NETMASK,
                        "{route}"
                    );
                    assert_eq!(
                        addrs(&msg),
                        vec![Addr::Ip(route.destination), ip(gateway), ip(mask)],
                        "{route}"
                    );
                    assert_eq!(msg.hdr.rtm_index, 0, "{route}");
                    // Byte for byte the unicast message, but for the flag
                    let unicast = req(&unicast, RTM_ADD);
                    assert_eq!(msg.slice().len(), unicast.slice().len(), "{route}");
                    assert_eq!(
                        msg.slice()[mem::size_of::<rt_msghdr>()..],
                        unicast.slice()[mem::size_of::<rt_msghdr>()..],
                        "{route}"
                    );
                }
            }
        }
    }

    #[test]
    fn add_rejects_if_scope_on_non_unicast() {
        for (kind, _) in REJECT_KINDS {
            let route = v6_route()
                .with_kind(kind)
                .with_if_name("lo0".to_string())
                .with_if_scope(true);
            for route in [route.clone(), route.with_gateway("::1".parse().unwrap())] {
                let Err(err) = add_or_del_route_req(&route, RTM_ADD as u8) else {
                    panic!("{route} added with if_scope");
                };
                assert_eq!(err.to_string(), "only unicast routes can use if_scope");
            }
        }
    }

    #[test]
    fn listed_scoped_route_can_be_deleted() {
        let other = other_if_index();
        for (kind, flag) in REJECT_KINDS {
            let listed = parse_on(other, RTF_UP | RTF_STATIC | RTF_IFSCOPE | flag, None);
            assert!(listed.if_scope());
            let msg = req(&listed, RTM_DELETE);
            assert_eq!(
                msg.hdr.rtm_flags as u32,
                RTF_STATIC | RTF_UP | RTF_IFSCOPE | flag,
                "{kind:?}"
            );
            assert_eq!(msg.hdr.rtm_index as u32, other);
        }
    }

    #[test]
    fn parse_reject_and_blackhole_flags() {
        let kinds = [
            (RTF_REJECT, RouteKind::Unreachable),
            (RTF_BLACKHOLE, RouteKind::Blackhole),
            // The loopback driver checks for blackhole first
            (RTF_REJECT | RTF_BLACKHOLE, RouteKind::Blackhole),
        ];
        for (flag, kind) in kinds {
            for gateway in [None, Some("127.0.0.1")] {
                let route = parse(RTF_UP | RTF_STATIC | flag, gateway);
                assert_eq!(route.kind(), kind, "{flag:#x} {gateway:?}");
                assert_eq!(route.gateway(), gateway.map(|gw| gw.parse().unwrap()));
                assert_eq!(route.if_index(), Some(lo0_index()));
            }
        }
    }

    #[test]
    fn parse_unicast_keeps_gateway() {
        let route = parse(RTF_UP | RTF_STATIC | RTF_GATEWAY, Some("192.0.2.1"));
        assert_eq!(route.kind(), RouteKind::Unicast);
        assert_eq!(route.gateway(), Some("192.0.2.1".parse().unwrap()));
    }

    #[test]
    fn listed_route_can_be_deleted() {
        for (kind, flag) in REJECT_KINDS {
            let listed = parse(RTF_UP | RTF_STATIC | RTF_GATEWAY | flag, Some("127.0.0.1"));
            listed.check().unwrap();
            let msg = req(&listed, RTM_DELETE);
            assert_eq!(
                msg.hdr.rtm_flags as u32,
                RTF_STATIC | RTF_UP | RTF_GATEWAY | flag,
                "{kind:?}"
            );
            assert_eq!(
                addrs(&msg),
                vec![ip("198.51.100.0"), ip("127.0.0.1"), ip("255.255.255.0")]
            );
        }
    }

    #[test]
    fn display_shows_kind_only_when_not_unicast() {
        let route = v6_route();
        assert_eq!(
            route.to_string(),
            "Route { destination: ::/1, gateway: None, if_index: None, if_name: None }"
        );
        assert_eq!(
            route.clone().with_kind(RouteKind::Blackhole).to_string(),
            "Route { destination: ::/1, gateway: None, if_index: None, if_name: None, kind: Blackhole }"
        );
        assert_eq!(
            route
                .with_kind(RouteKind::Unreachable)
                .with_gateway("::1".parse().unwrap())
                .to_string(),
            "Route { destination: ::/1, gateway: ::1, if_index: None, if_name: None, kind: Unreachable }"
        );
    }
}
#[cfg(all(test, target_os = "macos"))]
mod notification_regression_tests {
    use super::*;

    fn interface_message(mtu: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; std::mem::size_of::<libc::if_msghdr>()];
        let len = bytes.len() as u16;
        bytes[..2].copy_from_slice(&len.to_ne_bytes());
        bytes[2] = RTM_VERSION as u8;
        bytes[3] = libc::RTM_IFINFO as u8;
        let mtu_offset = std::mem::offset_of!(libc::if_msghdr, ifm_data)
            + std::mem::offset_of!(libc::if_data, ifi_mtu);
        assert_eq!(mtu_offset, std::mem::offset_of!(rt_msghdr, rtm_errno));
        bytes[mtu_offset..mtu_offset + 4].copy_from_slice(&mtu.to_ne_bytes());
        bytes
    }

    #[test]
    fn interface_mtu_is_not_an_errno() {
        for mtu in [1500, 9000] {
            let mut changes = Vec::new();
            deserialize_res_change(|change| changes.push(change), &interface_message(mtu)).unwrap();
            assert!(changes.is_empty());
        }
    }
    fn route_error_message(error: i32) -> Vec<u8> {
        let mut bytes = vec![0; std::mem::size_of::<rt_msghdr>()];
        let len = bytes.len() as u16;
        bytes[..2].copy_from_slice(&len.to_ne_bytes());
        bytes[2] = RTM_VERSION as u8;
        bytes[3] = RTM_GET as u8;
        let offset = std::mem::offset_of!(rt_msghdr, rtm_errno);
        bytes[offset..offset + 4].copy_from_slice(&error.to_ne_bytes());
        bytes
    }

    #[test]
    fn interface_notifications_do_not_hide_route_errors() {
        let mut bytes = interface_message(1500);
        bytes.extend_from_slice(&route_error_message(libc::EACCES));
        let error = deserialize_res(|_, _| panic!("unexpected route"), &bytes).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
    }

    #[test]
    fn short_address_notification_does_not_stop_following_messages() {
        let mut bytes = vec![4, 0, RTM_VERSION as u8, libc::RTM_NEWADDR as u8];
        bytes[..2].copy_from_slice(&4u16.to_ne_bytes());
        bytes.extend_from_slice(&route_error_message(libc::EACCES));
        let error = deserialize_res(|_, _| panic!("unexpected route"), &bytes).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
    }

    #[test]
    fn malformed_message_lengths_return_errors() {
        for bytes in [
            vec![1],
            vec![0, 0, 0, 0],
            vec![255, 255, 0, 0],
            vec![4, 0, RTM_VERSION as u8, RTM_GET as u8],
        ] {
            let error = deserialize_res_change(|_| {}, &bytes).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }
}

/// The table dump, on every target this module serves.
#[cfg(test)]
mod dump_tests {
    use super::*;

    /// A route message with a header and no addresses.
    fn header_only_get() -> Vec<u8> {
        let mut bytes = vec![0; std::mem::size_of::<rt_msghdr>()];
        let len = bytes.len() as u16;
        bytes[..2].copy_from_slice(&len.to_ne_bytes());
        bytes[2] = RTM_VERSION as u8;
        bytes[3] = RTM_GET as u8;
        bytes
    }

    /// A stand-in for the two-step `sysctl`: each round answers `needed[i]`
    /// bytes, then fails with `fails[i]`, or fills the whole buffer as a
    /// kernel does when the table outgrew it (`cut[i]`), or writes `dump`.
    #[derive(Default)]
    struct FakeDump {
        needed: Vec<usize>,
        fails: Vec<Option<i32>>,
        cut: Vec<bool>,
        dump: Vec<u8>,
        sized: usize,
        filled: usize,
    }

    impl FakeDump {
        fn call(&mut self, buf: Option<&mut [u8]>) -> io::Result<usize> {
            match buf {
                None => {
                    self.sized += 1;
                    Ok(self.needed[self.sized - 1])
                }
                Some(buf) => {
                    self.filled += 1;
                    let round = self.filled - 1;
                    if let Some(errno) = self.fails.get(round).copied().flatten() {
                        return Err(io::Error::from_raw_os_error(errno));
                    }
                    if self.cut.get(round).copied().unwrap_or(false) {
                        buf.fill(0xee);
                        return Ok(buf.len());
                    }
                    buf[..self.dump.len()].copy_from_slice(&self.dump);
                    Ok(self.dump.len())
                }
            }
        }
    }

    #[test]
    fn a_dump_that_filled_its_buffer_is_taken_again() {
        let message = header_only_get();
        let mut fake = FakeDump {
            needed: vec![message.len(); 2],
            cut: vec![true, false],
            dump: message.clone(),
            ..Default::default()
        };
        let buf = dump_with(|b| fake.call(b)).unwrap();
        assert_eq!(buf, message, "the second, complete dump");
        assert_eq!((fake.sized, fake.filled), (2, 2));
    }

    #[test]
    fn a_dump_that_keeps_filling_its_buffer_fails_with_enomem() {
        let mut fake = FakeDump {
            needed: vec![8; 3],
            cut: vec![true; 3],
            ..Default::default()
        };
        let error = dump_with(|b| fake.call(b)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOMEM));
        assert_eq!(fake.filled, 3, "three tries, then the error stands");
    }

    #[test]
    fn a_dump_of_a_table_that_shrank_keeps_only_what_was_written() {
        // The table shrank by 64 bytes between the two steps.
        let message = header_only_get();
        let mut fake = FakeDump {
            needed: vec![message.len() + 64],
            fails: vec![None],
            dump: message.clone(),
            ..Default::default()
        };
        let buf = dump_with(|b| fake.call(b)).unwrap();
        assert_eq!(buf, message, "only the bytes the second step wrote");
        deserialize_res(|_, _| {}, &buf).expect("the dump parses");

        // The buffer as the first step sized it ends in zeros, which do not.
        let mut unshortened = message.clone();
        unshortened.resize(message.len() + 64, 0);
        let error = deserialize_res(|_, _| {}, &unshortened).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_dump_of_a_table_that_grew_is_sized_again() {
        let message = header_only_get();
        let mut fake = FakeDump {
            needed: vec![message.len() - 8, message.len()],
            fails: vec![Some(libc::ENOMEM), None],
            dump: message.clone(),
            ..Default::default()
        };
        let buf = dump_with(|b| fake.call(b)).unwrap();
        assert_eq!(buf, message);
        assert_eq!((fake.sized, fake.filled), (2, 2));
    }

    #[test]
    fn a_dump_of_a_table_that_keeps_growing_fails_with_enomem() {
        let mut fake = FakeDump {
            needed: vec![8; 3],
            fails: vec![Some(libc::ENOMEM); 3],
            dump: Vec::new(),
            ..Default::default()
        };
        let error = dump_with(|b| fake.call(b)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOMEM));
        assert_eq!(fake.filled, 3, "three tries, then the error stands");
    }

    #[test]
    fn another_dump_error_is_returned_at_once() {
        let mut fake = FakeDump {
            needed: vec![8],
            fails: vec![Some(libc::EPERM)],
            dump: Vec::new(),
            ..Default::default()
        };
        let error = dump_with(|b| fake.call(b)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        assert_eq!(fake.filled, 1);
    }

    #[test]
    fn an_empty_table_is_an_empty_dump() {
        let mut fake = FakeDump {
            needed: vec![0],
            fails: Vec::new(),
            dump: Vec::new(),
            ..Default::default()
        };
        assert!(dump_with(|b| fake.call(b)).unwrap().is_empty());
        assert_eq!(fake.filled, 0, "nothing to fill");
    }

    #[test]
    fn a_fill_that_wrote_nothing_is_taken_again() {
        // The size query needed bytes, the fill wrote none, and the next size
        // query finds the table empty.
        let mut fake = FakeDump {
            needed: vec![8, 0],
            dump: Vec::new(),
            ..Default::default()
        };
        assert!(dump_with(|b| fake.call(b)).unwrap().is_empty());
        assert_eq!((fake.sized, fake.filled), (2, 1));
    }

    #[test]
    fn a_dump_that_keeps_writing_nothing_fails_with_enomem() {
        // FreeBSD's answer for a buffer it cannot wire.
        let mut fake = FakeDump {
            needed: vec![8; 3],
            dump: Vec::new(),
            ..Default::default()
        };
        let error = dump_with(|b| fake.call(b)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOMEM));
        assert_eq!(fake.filled, 3, "three tries, then the error stands");
    }

    /// The race on a real table, which needs the privilege to change it: one
    /// thread adds and deletes a host route while the table is listed. Run
    /// as root with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn listing_beside_a_route_added_and_deleted_never_fails() {
        use std::net::{IpAddr, Ipv4Addr};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};

        let mut manager = RouteManager::new().unwrap();
        let gateway = manager
            .list()
            .unwrap()
            .into_iter()
            .find_map(|r| match r.gateway() {
                Some(IpAddr::V4(gw)) if r.prefix() == 0 && !gw.is_unspecified() => Some(gw),
                _ => None,
            })
            .expect("an IPv4 default route with a gateway");
        let probe = Route::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 79)), 32)
            .with_gateway(IpAddr::V4(gateway));
        let stop = Arc::new(AtomicBool::new(false));
        // The churner proves it can change the table, then both threads meet,
        // so every listing below runs while the churn is under way.
        let churning = Arc::new(Barrier::new(2));
        let churn = {
            let (stop, churning, probe) = (stop.clone(), churning.clone(), probe.clone());
            std::thread::spawn(move || {
                let mut churner = RouteManager::new().unwrap();
                churner.add(&probe).unwrap();
                churner.delete(&probe).unwrap();
                churning.wait();
                let mut rounds = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    churner.add(&probe).unwrap();
                    churner.delete(&probe).unwrap();
                    rounds += 1;
                }
                rounds
            })
        };
        churning.wait();
        let mut failures = 0;
        for _ in 0..4_000 {
            if let Err(e) = manager.list() {
                eprintln!("list: {e}");
                failures += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let rounds = churn.join().unwrap();
        eprintln!("4000 lists beside {rounds} adds and deletes: {failures} failed");
        assert!(rounds > 0, "the table changed while it was listed");
        assert_eq!(failures, 0);
    }
}
