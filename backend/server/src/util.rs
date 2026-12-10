//! Small helpers: server clock, ISO dates, OS randomness, constant-time compare, client network
//! keys, trusted-proxy CIDRs and phone masking for logs. Ports of the Worker's `util.rs` where the
//! Worker has one.

use std::net::{IpAddr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

/// Server clock (the system clock, kept right by chrony on EC2) in ms since the epoch.
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A server time (ms since the epoch) that serializes as `2026-12-12T06:12:34.567Z`, like
/// JavaScript's `toISOString` (and the Worker).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Iso(pub u64);

impl Iso {
    fn bytes(self) -> [u8; 24] {
        let ms = self.0;
        let secs = ms / 1000;
        let days = (secs / 86_400) as i64;
        let sod = secs % 86_400;
        let (year, month, day) = civil_from_days(days);
        let mut b = *b"0000-00-00T00:00:00.000Z";
        let mut put = |at: usize, width: usize, mut v: u64| {
            for i in (at..at + width).rev() {
                b[i] = b'0' + (v % 10) as u8;
                v /= 10;
            }
        };
        put(0, 4, year.clamp(0, 9999) as u64);
        put(5, 2, month);
        put(8, 2, day);
        put(11, 2, sod / 3600);
        put(14, 2, (sod % 3600) / 60);
        put(17, 2, sod % 60);
        put(20, 3, ms % 1000);
        b
    }
}

impl serde::Serialize for Iso {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let b = self.bytes();
        s.serialize_str(std::str::from_utf8(&b).unwrap_or_default())
    }
}

/// [`Iso`] as a `String`.
pub fn iso(ms: u64) -> String {
    String::from_utf8_lossy(&Iso(ms).bytes()).into_owned()
}

/// India time for logs: `2026-12-12 06:00:00 IST`.
pub fn ist(ms: u64) -> String {
    let b = Iso(ms + 19_800_000).bytes();
    format!("{} {} IST", String::from_utf8_lossy(&b[..10]), String::from_utf8_lossy(&b[11..19]))
}

/// Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u64, u64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month as u64, day as u64)
}

/// Days since 1970-01-01 for a civil date (inverse of [`civil_from_days`]).
fn days_from_civil(year: i64, month: u64, day: u64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy as i64;
    era * 146_097 + doe - 719_468
}

/// Parses an RFC 3339 date-time with an offset (`2026-12-12T06:00:00+05:30`, `…Z`, optional
/// fraction, `T` or a space) to ms since the epoch. A plain date (`2026-12-12`) is midnight UTC,
/// as in JavaScript's `Date.parse`. A date-time without an offset is refused: on a server it would
/// depend on the machine's time zone.
pub fn parse_date_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<u64> {
        let part = b.get(r)?;
        if part.is_empty() || !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        part.iter().try_fold(0u64, |acc, d| acc.checked_mul(10)?.checked_add(u64::from(d - b'0')))
    };
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (year, month, day) = (num(0..4)? as i64, num(5..7)?, num(8..10)?);
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let mut ms: i64 = days * 86_400_000;
    if b.len() == 10 {
        return u64::try_from(ms).ok();
    }
    if !matches!(b[10], b'T' | b't' | b' ') || b.len() < 16 || b[13] != b':' {
        return None;
    }
    let (hour, minute) = (num(11..13)?, num(14..16)?);
    let mut i = 16;
    let mut second = 0;
    let mut millis = 0;
    if b.get(i) == Some(&b':') {
        second = num(i + 1..i + 3)?;
        i += 3;
        if b.get(i) == Some(&b'.') || b.get(i) == Some(&b',') {
            let start = i + 1;
            let mut end = start;
            while b.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end == start {
                return None;
            }
            // Milliseconds: the first three digits (more precision is cut, as in JavaScript).
            let digits = &b[start..end.min(start + 3)];
            millis = digits.iter().fold(0u64, |acc, d| acc * 10 + u64::from(d - b'0'));
            for _ in digits.len()..3 {
                millis *= 10;
            }
            i = end;
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let offset_min: i64 = match b.get(i) {
        Some(b'Z' | b'z') if i + 1 == b.len() => 0,
        Some(&sign @ (b'+' | b'-')) => {
            let (oh, om) = match b.len() - i - 1 {
                5 if b[i + 3] == b':' => (num(i + 1..i + 3)?, num(i + 4..i + 6)?),
                4 => (num(i + 1..i + 3)?, num(i + 3..i + 5)?),
                2 => (num(i + 1..i + 3)?, 0),
                _ => return None,
            };
            if oh > 23 || om > 59 {
                return None;
            }
            let m = (oh * 60 + om) as i64;
            if sign == b'-' {
                -m
            } else {
                m
            }
        }
        _ => return None,
    };
    ms += (hour * 3_600_000 + minute * 60_000 + second * 1000 + millis) as i64;
    ms -= offset_min * 60_000;
    u64::try_from(ms).ok()
}

fn days_in_month(year: i64, month: u64) -> u64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// `n` bytes from the operating system's CSPRNG.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| format!("OS randomness failed: {e}"))?;
    Ok(buf)
}

pub fn random_u64() -> Result<u64, String> {
    Ok(u64::from_le_bytes(random_bytes::<8>()?))
}

/// 32 lowercase hex characters (128 random bits).
pub fn random_hex_id() -> Result<String, String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(32);
    for byte in random_bytes::<16>()? {
        s.push(HEX[(byte >> 4) as usize] as char);
        s.push(HEX[(byte & 15) as usize] as char);
    }
    Ok(s)
}

/// Constant-time string equality (time depends only on the lengths, not on where they differ).
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u64;
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= u64::from(x ^ y);
    }
    diff == 0
}

/// An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`, how a dual-stack socket reports IPv4 peers) as
/// the IPv4 address it stands for.
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

/// Rate-limit key for a client: an IPv4 address as is; for IPv6 its /64 network, since one phone
/// or home gets a whole /64 and could otherwise rotate through addresses at will.
pub fn client_key(ip: IpAddr) -> String {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
    }
}

/// One `X-Forwarded-For` entry: a bare address, or (from some proxies) `[v6]`, `[v6]:port`,
/// `v4:port`.
pub fn parse_forwarded_ip(s: &str) -> Option<IpAddr> {
    let s = s.trim();
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Ok(sa) = s.parse::<SocketAddr>() {
        return Some(sa.ip());
    }
    s.strip_prefix('[').and_then(|r| r.strip_suffix(']')).and_then(|r| r.parse().ok())
}

/// A network in CIDR notation (`172.30.10.0/24`, `::1/128`; a bare address is a single host).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    net: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn parse(s: &str) -> Option<Cidr> {
        let s = s.trim();
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a.trim(), Some(p.trim())),
            None => (s, None),
        };
        let net: IpAddr = addr.parse().ok()?;
        let max = if net.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => p.parse::<u8>().ok()?,
            Some(_) => return None,
            None => max,
        };
        (prefix <= max).then_some(Cidr { net, prefix })
    }

    /// True if `ip` is inside this network. IPv4-mapped IPv6 addresses count as IPv4.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.net, canonical_ip(ip)) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = if self.prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(self.prefix)) };
                (u32::from(net) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = if self.prefix == 0 { 0 } else { u128::MAX << (128 - u32::from(self.prefix)) };
                (u128::from(net) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.net, self.prefix)
    }
}

/// The client address of a request. With `trust_proxy`, and only when the TCP peer is one of the
/// `trusted` proxies (Caddy), the rightmost `X-Forwarded-For` entry (the one the proxy added) is
/// used; otherwise, or if that entry is missing or unreadable, the peer address.
pub fn client_ip<'a>(
    peer: IpAddr,
    forwarded_for: impl Iterator<Item = &'a str>,
    trust_proxy: bool,
    trusted: &[Cidr],
) -> IpAddr {
    let peer = canonical_ip(peer);
    if !trust_proxy || !trusted.iter().any(|c| c.contains(peer)) {
        return peer;
    }
    let rightmost = forwarded_for.filter_map(|h| h.rsplit(',').map(str::trim).find(|v| !v.is_empty())).last();
    rightmost.and_then(parse_forwarded_ip).map_or(peer, canonical_ip)
}

/// A phone for the logs: `9876543210` → `98•••••210`.
pub fn log_phone(phone: &str) -> String {
    let chars: Vec<char> = phone.chars().collect();
    if chars.len() < 6 {
        return "•••••".to_string();
    }
    let mut out: String = chars[..2].iter().collect();
    out.push_str("•••••");
    out.extend(&chars[chars.len() - 3..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_matches_javascript() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(iso(1_765_500_000_000), "2025-12-12T00:40:00.000Z");
        assert_eq!(iso(1_797_013_799_999), "2026-12-11T18:29:59.999Z");
        assert_eq!(iso(4_102_444_800_000), "2100-01-01T00:00:00.000Z");
        assert_eq!(ist(1_797_013_800_000), "2026-12-12 00:00:00 IST");
    }

    #[test]
    fn dates_parse_like_javascript() {
        // Values checked against Date.parse in Node.
        assert_eq!(parse_date_ms("2026-12-12T06:00:00+05:30"), Some(1_797_035_400_000));
        assert_eq!(parse_date_ms("2026-12-12T00:30:00Z"), Some(1_797_035_400_000));
        assert_eq!(parse_date_ms(" 2026-12-12T00:30:00.250Z "), Some(1_797_035_400_250));
        assert_eq!(parse_date_ms("2026-12-12T00:30:00.2Z"), Some(1_797_035_400_200));
        assert_eq!(parse_date_ms("2026-12-12 06:00+0530"), Some(1_797_035_400_000));
        assert_eq!(parse_date_ms("2026-12-11T19:00:00-05:30"), Some(1_797_035_400_000));
        assert_eq!(parse_date_ms("2026-12-12"), Some(1_797_033_600_000));
        assert_eq!(parse_date_ms("2026-12-12T23:59:59+05:30"), Some(1_797_100_199_000));
        assert_eq!(parse_date_ms("2028-02-29T00:00:00Z"), Some(1_835_395_200_000));
        for bad in ["", "soon", "2026-12-12T06:00:00", "2026-13-01T00:00:00Z", "2026-02-29T00:00:00Z", "2026-12-12T24:00:00Z", "2026-12-12T06:00:00+5:30", "2026-12-12T06:00:00Zjunk", "1969-12-31T23:59:59Z"] {
            assert_eq!(parse_date_ms(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn client_keys() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(client_key(ip("203.0.113.7")), "203.0.113.7");
        let a = client_key(ip("2405:201:e01a:b0c3:1c2d:3e4f:5a6b:7c8d"));
        assert_eq!(a, "2405:201:e01a:b0c3::/64");
        assert_eq!(a, client_key(ip("2405:0201:E01A:B0C3::1")));
        assert_ne!(a, client_key(ip("2405:201:e01a:b0c4::1")));
        assert_eq!(client_key(ip("::ffff:203.0.113.7")), "203.0.113.7");
    }

    #[test]
    fn cidrs() {
        let c = Cidr::parse("172.30.10.0/24").unwrap();
        assert!(c.contains("172.30.10.5".parse().unwrap()));
        assert!(c.contains("::ffff:172.30.10.200".parse().unwrap()));
        assert!(!c.contains("172.30.11.5".parse().unwrap()));
        assert!(!c.contains("::1".parse().unwrap()));
        let lo6 = Cidr::parse("::1/128").unwrap();
        assert!(lo6.contains("::1".parse().unwrap()));
        assert!(!lo6.contains("::2".parse().unwrap()));
        let v6 = Cidr::parse("fd00:30::/32").unwrap();
        assert!(v6.contains("fd00:30:ffff::9".parse().unwrap()));
        assert!(!v6.contains("fd00:31::9".parse().unwrap()));
        assert_eq!(Cidr::parse("10.0.0.1"), Cidr::parse("10.0.0.1/32"));
        assert!(Cidr::parse("0.0.0.0/0").unwrap().contains("8.8.8.8".parse().unwrap()));
        for bad in ["", "10.0.0.0/33", "::/129", "10.0.0.0/", "10.0.0.0/x", "nope/8", "10.0.0/8"] {
            assert_eq!(Cidr::parse(bad), None, "{bad:?}");
        }
    }

    fn trusted(list: &str) -> Vec<Cidr> {
        list.split(',').map(|s| Cidr::parse(s).unwrap()).collect()
    }

    #[test]
    fn client_ip_from_a_trusted_proxy() {
        let t = trusted("127.0.0.1/32,::1/128,172.30.10.0/24");
        let caddy = "172.30.10.2".parse().unwrap();
        // Rightmost entry = the one Caddy appended; earlier entries are whatever the client sent.
        let got = client_ip(caddy, ["6.6.6.6, 49.36.1.2"].into_iter(), true, &t);
        assert_eq!(got, "49.36.1.2".parse::<IpAddr>().unwrap());
        // Several headers: the last value of the last header.
        let got = client_ip(caddy, ["1.1.1.1", "2.2.2.2,  49.36.1.3 "].into_iter(), true, &t);
        assert_eq!(got, "49.36.1.3".parse::<IpAddr>().unwrap());
        // Loopback proxy (Caddy on the host), dual-stack peer form.
        let got = client_ip("::ffff:127.0.0.1".parse().unwrap(), ["49.36.1.4"].into_iter(), true, &t);
        assert_eq!(got, "49.36.1.4".parse::<IpAddr>().unwrap());
        // Missing or unreadable header: the peer.
        assert_eq!(client_ip(caddy, std::iter::empty(), true, &t), caddy);
        assert_eq!(client_ip(caddy, ["garbage"].into_iter(), true, &t), caddy);
        // TRUST_PROXY off: the header is never read.
        assert_eq!(client_ip(caddy, ["49.36.1.2"].into_iter(), false, &t), caddy);
    }

    #[test]
    fn forged_forwarded_for_from_an_untrusted_peer_is_ignored() {
        let t = trusted("127.0.0.1/32,::1/128,172.30.10.0/24");
        let attacker: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(client_ip(attacker, ["127.0.0.1"].into_iter(), true, &t), attacker);
        let other_bridge: IpAddr = "172.30.11.2".parse().unwrap();
        assert_eq!(client_ip(other_bridge, ["1.2.3.4"].into_iter(), true, &t), other_bridge);
        // Default list (loopback only): a Docker-network peer is not trusted.
        let default = trusted("127.0.0.1/32,::1/128");
        assert_eq!(client_ip("172.30.10.2".parse().unwrap(), ["1.2.3.4"].into_iter(), true, &default), "172.30.10.2".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn client_ip_ipv6() {
        let t = trusted("::1/128,fd00:30::/64");
        let proxy: IpAddr = "fd00:30::2".parse().unwrap();
        let got = client_ip(proxy, ["2405:201:e01a:b0c3::99"].into_iter(), true, &t);
        assert_eq!(client_key(got), "2405:201:e01a:b0c3::/64");
        let got = client_ip("::1".parse().unwrap(), ["[2405:201:e01a:b0c3::7]:443"].into_iter(), true, &t);
        assert_eq!(got, "2405:201:e01a:b0c3::7".parse::<IpAddr>().unwrap());
        let outsider: IpAddr = "2001:db8::5".parse().unwrap();
        assert_eq!(client_ip(outsider, ["::1"].into_iter(), true, &t), outsider);
    }

    #[test]
    fn ct_eq_works() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(ct_eq("", ""));
    }

    #[test]
    fn log_phone_masks() {
        assert_eq!(log_phone("9876543210"), "98•••••210");
        assert_eq!(log_phone("12"), "•••••");
    }

    #[test]
    fn random_ids() {
        let a = random_hex_id().unwrap();
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_ne!(a, random_hex_id().unwrap());
    }
}
