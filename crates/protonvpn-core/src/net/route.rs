//! Reading the kernel's routing decision — the local half of exception #3
//! (`docs/architecture.md` §13).
//!
//! The question here is not "how does the VPN work", it is "where would the kernel send this
//! program's traffic, from which address, and by which interface". A **connected UDP socket**
//! answers the first two: `connect()` makes the kernel run its route lookup, `getsockname()`
//! reports the source address it picked, and no packet is ever sent — the socket is dropped without
//! a single write. The interface is the one that owns that address, and the kernel's own interface
//! list answers it (`getifaddrs(3)`).
//!
//! That is the only system fact the SOCKS5 proxy needs, and it is available without NetworkManager,
//! without D-Bus and without touching a single Proton file: it is the same question any ordinary
//! client asks the kernel when it opens a socket. We do not learn what the tunnel is; we learn which
//! address and interface the kernel picks now, and whether it still picks them.
//!
//! One more fact is read, and only when the gate is being opened: the interface the **main table's**
//! default route leaves by. A VPN that is really up takes off-link traffic out of the main table
//! (Proton installs a policy rule and its own table for that), so an answer that still leaves by
//! the main table's device is the ordinary internet, not the tunnel, whatever the CLI says.

use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::ptr;
use std::sync::Mutex;

use crate::i18n::I18n;

/// The off-link destination the route lookup is aimed at. It is **never contacted**: the socket
/// exists only so the kernel has something to route, and it is closed without a write. A literal
/// address, so the lookup cannot depend on a resolver.
const OFF_LINK: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
/// Any port will do; the socket is never used.
const OFF_LINK_PORT: u16 = 53;

/// The kernel's answer, pinned: the interface off-link traffic leaves by, and the source address
/// it picks there.
///
/// The address is the route's identity — it is what the watchdog compares — and it is also the
/// second half of the check on every dial. The interface is the handle: every dial binds its socket
/// to it *before* connecting, so the kernel looks the route up with that interface fixed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub device: String,
    pub source: Ipv4Addr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteError {
    /// The kernel has no route to an off-link destination at all. The string is the kernel's own
    /// complaint, and is empty when there is none to quote — a scripted answer has no `errno`.
    NoRoute(String),
    /// The kernel answered, but with an address that cannot be a source address.
    Unusable(String),
    /// The kernel answered, and the answer leaves by the interface that carries the main table's
    /// ordinary default route — the tunnel is not in the path, whatever the CLI says.
    NotTunnel { device: String },
}

impl RouteError {
    /// One line for the console and the proxy's card.
    ///
    /// A catalogue rather than `Display`, for the reason [`crate::socks5::Closed::describe`]
    /// gives: this is a sentence shown to a person. The kernel's own complaint inside it is data
    /// and is never translated.
    pub fn describe(&self, i18n: &I18n) -> String {
        match self {
            Self::NoRoute(detail) if detail.is_empty() => i18n.core_route_unreachable(),
            Self::NoRoute(detail) => i18n.core_route_unreachable_detail(detail),
            Self::Unusable(address) => i18n.core_route_unusable(address),
            Self::NotTunnel { device } => i18n.core_route_not_tunnel(device),
        }
    }
}

/// Reports the route the kernel would take for off-link IPv4 traffic: the source address and the
/// interface it leaves by.
///
/// A trait so the proxy's fail-closed logic can be tested without a VPN, a route or a network —
/// the same seam [`crate::engine::EngineOptions::program`] is for the CLI.
pub trait RouteProbe: Send + Sync + 'static {
    /// The source address alone: the cheap question the watchdog and every dial ask.
    fn source(&self) -> Result<Ipv4Addr, RouteError>;

    /// The source address and the interface it leaves by, refused when that interface is the one
    /// carrying the ordinary default route. The expensive question, asked once at each arming.
    fn claim(&self) -> Result<Claim, RouteError>;
}

/// The real probe. `source` is two syscalls; `claim` adds the interface and the main table's
/// default on top of it, once per arming.
#[derive(Debug, Default, Clone, Copy)]
pub struct Kernel;

impl RouteProbe for Kernel {
    /// One `connect(2)`, one `getsockname(2)`, no packets.
    fn source(&self) -> Result<Ipv4Addr, RouteError> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .map_err(|error| RouteError::NoRoute(error.to_string()))?;
        socket
            .connect((OFF_LINK, OFF_LINK_PORT))
            .map_err(|error| RouteError::NoRoute(error.to_string()))?;
        let local = socket
            .local_addr()
            .map_err(|error| RouteError::NoRoute(error.to_string()))?
            .ip();
        match local {
            IpAddr::V4(ip) if usable_source(ip) => Ok(ip),
            other => Err(RouteError::Unusable(other.to_string())),
        }
    }

    fn claim(&self) -> Result<Claim, RouteError> {
        let source = self.source()?;
        // The address the kernel just picked as a source is on an interface by construction; if it
        // is already gone, there is no route to speak of and the generic answer is the honest one.
        let device = device_of(source).ok_or_else(|| RouteError::NoRoute(String::new()))?;
        if main_default_device()?.as_deref() == Some(device.as_str()) {
            return Err(RouteError::NotTunnel { device });
        }
        Ok(Claim { device, source })
    }
}

/// The interface that owns `source`, or `None` if the address is on none of them any more.
fn device_of(source: Ipv4Addr) -> Option<String> {
    // SAFETY: `getifaddrs` fills a list owned by libc, released exactly once by `freeifaddrs`
    // below; every pointer is checked for null before it is read, and `ifa_name` is a
    // NUL-terminated string owned by that list.
    unsafe {
        let mut list: *mut libc::ifaddrs = ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return None;
        }
        let mut found = None;
        let mut cursor = list;
        while !cursor.is_null() {
            let entry = &*cursor;
            if !entry.ifa_addr.is_null() && (*entry.ifa_addr).sa_family as i32 == libc::AF_INET {
                let address = &*(entry.ifa_addr as *const libc::sockaddr_in);
                if Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)) == source {
                    found = Some(
                        CStr::from_ptr(entry.ifa_name)
                            .to_string_lossy()
                            .into_owned(),
                    );
                    break;
                }
            }
            cursor = entry.ifa_next;
        }
        libc::freeifaddrs(list);
        found
    }
}

/// The interface the main table's default route leaves by, straight from the kernel's own table.
///
/// `/proc/net/route` is the IPv4 main table, the one an ordinary client uses before any policy
/// rule of the tunnel's is applied. It is read, not parsed from a command's output: no process is
/// spawned, and there is no locale or width to depend on.
fn main_default_device() -> Result<Option<String>, RouteError> {
    let table = std::fs::read_to_string("/proc/net/route")
        .map_err(|error| RouteError::NoRoute(error.to_string()))?;
    Ok(default_device(&table))
}

/// The least-metric default route in a `/proc/net/route` table, if it has one.
///
/// The file is the table as the kernel prints it: a header line, then `Iface Destination Gateway
/// Flags RefCnt Use Metric Mask MTU Window IRTT` per route. A default route is `00000000`/`00000000`.
fn default_device(table: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in table.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 8 || fields[1] != "00000000" || fields[7] != "00000000" {
            continue;
        }
        let metric = fields[6].parse::<u32>().unwrap_or(u32::MAX);
        if best.as_ref().is_none_or(|(current, _)| metric < *current) {
            best = Some((metric, fields[0].to_string()));
        }
    }
    best.map(|(_, device)| device)
}

/// An address the kernel could only have picked because there is no real route: never a source.
/// Refusing it is the fail-closed reading — we would rather refuse every connection than bind to
/// something that cannot reach anything.
fn usable_source(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_loopback() && !ip.is_broadcast() && !ip.is_multicast()
}

/// A scripted answer, the way a test holds the kernel still. The interface is always the same, so a
/// test says only what it is about: the address the kernel picks.
const SCRIPTED_DEVICE: &str = "proton0";

/// A probe whose answer the caller sets. Test seam, in the spirit of `EngineOptions::program`:
/// production code always uses [`Kernel`].
#[derive(Debug, Default)]
pub struct ScriptedRoute {
    /// `None` means "no route", which is a real answer on a machine that is offline.
    answer: Mutex<Option<Ipv4Addr>>,
}

impl ScriptedRoute {
    pub fn new(answer: Ipv4Addr) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            answer: Mutex::new(Some(answer)),
        })
    }

    /// The kernel starts choosing a different address — a tunnel going up, or coming down.
    pub fn set(&self, answer: Ipv4Addr) {
        *self.answer.lock().unwrap_or_else(|p| p.into_inner()) = Some(answer);
    }

    /// There is no route any more.
    pub fn lose(&self) {
        *self.answer.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

impl RouteProbe for ScriptedRoute {
    fn source(&self) -> Result<Ipv4Addr, RouteError> {
        match *self.answer.lock().unwrap_or_else(|p| p.into_inner()) {
            Some(source) => Ok(source),
            // No kernel was asked, so there is no complaint to quote: the reason is the absence
            // itself, and `describe` has a sentence for exactly that.
            None => Err(RouteError::NoRoute(String::new())),
        }
    }

    fn claim(&self) -> Result<Claim, RouteError> {
        Ok(Claim {
            device: SCRIPTED_DEVICE.to_string(),
            source: self.source()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scripted_probe_says_what_it_was_told() {
        let probe = ScriptedRoute::new(Ipv4Addr::new(10, 2, 0, 2));
        assert_eq!(probe.claim().unwrap().source, Ipv4Addr::new(10, 2, 0, 2));
        probe.set(Ipv4Addr::new(192, 168, 1, 10));
        assert_eq!(
            probe.claim().unwrap().source,
            Ipv4Addr::new(192, 168, 1, 10)
        );
        probe.lose();
        assert!(matches!(probe.claim(), Err(RouteError::NoRoute(_))));
    }

    #[test]
    fn addresses_that_cannot_be_a_source_are_refused() {
        assert!(usable_source(Ipv4Addr::new(10, 2, 0, 2)));
        assert!(!usable_source(Ipv4Addr::UNSPECIFIED));
        assert!(!usable_source(Ipv4Addr::LOCALHOST));
        assert!(!usable_source(Ipv4Addr::BROADCAST));
        assert!(!usable_source(Ipv4Addr::new(224, 0, 0, 1)));
    }

    /// The main table is read, not guessed: a default route is `00000000`/`00000000`, and when
    /// there is more than one the least metric wins, as it does for the kernel.
    #[test]
    fn the_main_table_default_is_read_from_the_kernel_table() {
        let table = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0100000A\t0003\t0\t0\t1000\t00000000\t0\t0\t0
wlan0\t00000000\t0100000A\t0003\t0\t0\t600\t00000000\t0\t0\t0
wlan0\t0000000A\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0
";
        assert_eq!(default_device(table), Some("wlan0".to_string()));
        assert_eq!(default_device("Iface\n"), None);
    }

    /// Not an assertion about this machine's network, which may be offline: it asserts that the
    /// real probe answers or fails, and never invents an unusable source or an unnamed interface.
    #[test]
    fn the_real_probe_answers_or_says_why_not() {
        let i18n = I18n::new(crate::i18n::Locale::SOURCE);
        match Kernel.claim() {
            Ok(claim) => {
                assert!(usable_source(claim.source), "{claim:?}");
                assert!(!claim.device.is_empty(), "{claim:?}");
            }
            Err(error) => assert!(!error.describe(&i18n).is_empty()),
        }
    }

    #[test]
    fn a_lost_route_says_so_without_inventing_a_reason() {
        let i18n = I18n::new(crate::i18n::Locale::SOURCE);
        let probe = ScriptedRoute::default();
        assert_eq!(
            probe.claim().unwrap_err().describe(&i18n),
            "no route to the outside"
        );
    }

    /// A route that still leaves by the ordinary default is the internet, not the tunnel, and it
    /// says so with the interface's own name in it.
    #[test]
    fn a_route_by_the_ordinary_default_is_not_a_tunnel() {
        let i18n = I18n::new(crate::i18n::Locale::SOURCE);
        assert_eq!(
            RouteError::NotTunnel {
                device: "wlan0".to_string()
            }
            .describe(&i18n),
            "the kernel's route leaves by wlan0, not through a tunnel"
        );
    }
}
