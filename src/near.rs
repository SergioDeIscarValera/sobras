//! The shortest way between two machines. A pool is often joined through a VPN, and two of its
//! machines may be in the same house: then they call each other without it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// The address of this machine in the network that takes it outside. A VPN goes over it, so
/// nothing is nearer. Nothing is sent to know it.
pub fn own() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // One of those that are only for documents: it is never in a network of a house.
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(own) if own.is_private() => Some(own),
        _ => None,
    }
}

/// Where a machine is called from another one: as the coordinator sees it, and before that by
/// the network of the house, if both seem to be in the same. Two houses may have the same
/// numbers, and then whoever answers there does not have the key.
pub fn ways(from: Option<Ipv4Addr>, to: Option<Ipv4Addr>, seen: SocketAddr) -> String {
    let house = |one: Ipv4Addr| one.octets()[..3].to_vec();
    match (from, to) {
        (Some(from), Some(to))
            if from != to && house(from) == house(to) && seen.ip() != IpAddr::V4(to) =>
        {
            format!("{to}:{},{seen}", seen.port())
        }
        _ => seen.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_those_of_one_house_call_each_other_without_the_vpn() {
        let at = |last| Some(Ipv4Addr::new(192, 168, 1, last));
        let seen: SocketAddr = "10.9.0.7:7629".parse().unwrap();
        assert_eq!(ways(at(2), at(7), seen), "192.168.1.7:7629,10.9.0.7:7629");
        let other = Some(Ipv4Addr::new(192, 168, 2, 2));
        for (from, to) in [(other, at(7)), (at(7), at(7)), (None, at(7)), (at(2), None)] {
            assert_eq!(ways(from, to, seen), "10.9.0.7:7629");
        }
        let direct = "192.168.1.7:7629".parse().unwrap();
        assert_eq!(ways(at(2), at(7), direct), "192.168.1.7:7629");
    }
}
