//! Host network interface information used by egress policy.

use std::io;
use std::net::IpAddr;

/// Return every IPv4 and IPv6 address assigned to a host interface.
///
/// Entries are exact addresses; callers should block them as host routes.
#[cfg(unix)]
pub fn interface_addresses() -> io::Result<Vec<IpAddr>> {
    use std::net::{Ipv4Addr, Ipv6Addr};

    let mut head = std::ptr::null_mut();
    // SAFETY: `head` is a valid out pointer. The returned list is traversed
    // only until null and released exactly once below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    struct List(*mut libc::ifaddrs);
    impl Drop for List {
        fn drop(&mut self) {
            // SAFETY: pointer is the list returned by getifaddrs.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let _list = List(head);
    let mut addresses = Vec::new();
    let mut entry = head;
    while !entry.is_null() {
        // SAFETY: `entry` points to a node in the live getifaddrs list.
        let item = unsafe { &*entry };
        if !item.ifa_addr.is_null() {
            // SAFETY: ifa_addr points to a sockaddr whose family selects its
            // concrete sockaddr type, as specified by getifaddrs.
            let family = unsafe { (*item.ifa_addr).sa_family as i32 };
            match family {
                libc::AF_INET => {
                    // SAFETY: family is AF_INET, so the pointer is sockaddr_in.
                    let addr = unsafe { (*(item.ifa_addr.cast::<libc::sockaddr_in>())).sin_addr };
                    addresses.push(IpAddr::V4(Ipv4Addr::from(addr.s_addr.to_ne_bytes())));
                }
                libc::AF_INET6 => {
                    // SAFETY: family is AF_INET6, so the pointer is sockaddr_in6.
                    let addr = unsafe { (*(item.ifa_addr.cast::<libc::sockaddr_in6>())).sin6_addr };
                    addresses.push(IpAddr::V6(Ipv6Addr::from(addr.s6_addr)));
                }
                _ => {}
            }
        }
        entry = item.ifa_next;
    }
    addresses.sort();
    addresses.dedup();
    Ok(addresses)
}

/// Interface enumeration is currently available only on Unix.
#[cfg(not(unix))]
pub fn interface_addresses() -> io::Result<Vec<IpAddr>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "interface address enumeration is unsupported on this platform",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::interface_addresses;

    #[test]
    fn interface_query_returns_a_deduplicated_list() {
        let addresses = interface_addresses().expect("query interfaces");
        let mut sorted = addresses.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(addresses, sorted);
    }
}
