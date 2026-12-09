// IPv4 устройства в локальной сети — по ним служба доступна с телефона и в TorrStream
#[cfg(unix)]
pub fn lan_addresses() -> Vec<String> {
    let mut list = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return list;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            cur = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || (*ifa.ifa_addr).sa_family as i32 != libc::AF_INET {
                continue;
            }
            if ifa.ifa_flags & (libc::IFF_UP as u32) == 0 || ifa.ifa_flags & (libc::IFF_LOOPBACK as u32) != 0 {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy().to_lowercase();
            // docker0, veth*, br-* и туннели — не то, по чему к нам придёт телефон
            if ["docker", "veth", "br-", "virbr"].iter().any(|p| name.starts_with(p)) {
                continue;
            }
            let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
            let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            let b = ip.octets();
            if ip.is_loopback() || (b[0] == 169 && b[1] == 254) {
                continue;
            }
            let s = ip.to_string();
            if !list.contains(&s) {
                list.push(s);
            }
        }
        libc::freeifaddrs(ifap);
    }
    list
}

#[cfg(not(unix))]
pub fn lan_addresses() -> Vec<String> {
    // Без getifaddrs: адрес, с которого ушёл бы пакет в интернет
    let mut list = Vec::new();
    if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if s.connect("8.8.8.8:80").is_ok() {
            if let Ok(a) = s.local_addr() {
                list.push(a.ip().to_string());
            }
        }
    }
    list
}
