//! An encrypted connection between two machines that know each other by key.
//! TLS 1.3 with raw public keys (RFC 7250): there are no certificates, no
//! names and no authorities, only the key each side expects.

use std::io::{self, Error, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption};
use rustls::crypto::{aws_lc_rs::default_provider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::AlwaysResolvesServerRawPublicKeys;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::version::TLS13;
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, DistinguishedName,
    ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use zstd::bulk::{Compressor, Decompressor};
use zstd::zstd_safe::compress_bound;

use crate::Result;
use crate::id::Key;
use crate::identity::{Identity, key_of};

/// Longer than any wait the protocol makes on purpose.
const SILENCE: Duration = Duration::from_secs(20);
const GREETING: Duration = Duration::from_secs(5);
/// How long a machine of the same house may take to answer.
const NEAR: Duration = Duration::from_millis(300);
const LARGEST_MESSAGE: usize = 64 << 20;
const CHUNK: usize = 256 * 1024;
/// The length of a chunk goes before it, and this bit says that it is packed.
const HEAD: usize = 4;
const PACKED: u32 = 1 << 31;
const WORTH_PACKING: u64 = 1024;
/// After a chunk that does not get smaller, how many go as they are.
const UNPACKED: usize = 16;

/// Accepts the key it was given, or any key when it was given none. Whoever
/// accepts any must look at `Channel::peer` before obeying it.
#[derive(Debug)]
struct Expect(Option<Key>);

impl Expect {
    fn check(&self, public: &CertificateDer) -> std::result::Result<(), rustls::Error> {
        match key_of(public) {
            Some(key) if self.0.is_none_or(|expected| expected == key) => Ok(()),
            _ => Err(CertificateError::ApplicationVerificationFailure.into()),
        }
    }

    fn signature(
        message: &[u8],
        public: &CertificateDer,
        signed: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let public = SubjectPublicKeyInfoDer::from(public.as_ref());
        let algorithms = default_provider().signature_verification_algorithms;
        verify_tls13_signature_with_raw_key(message, &public, signed, &algorithms)
    }
}

/// Both sides check the same things under different names.
macro_rules! signatures {
    () => {
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer,
            _: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("only TLS 1.3 is spoken here".into()))
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            public: &CertificateDer,
            signed: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Expect::signature(message, public, signed)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![SignatureScheme::ED25519]
        }

        fn requires_raw_public_keys(&self) -> bool {
            true
        }
    };
}

impl ServerCertVerifier for Expect {
    fn verify_server_cert(
        &self,
        public: &CertificateDer,
        _: &[CertificateDer],
        _: &ServerName,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        self.check(public).map(|()| ServerCertVerified::assertion())
    }

    signatures!();
}

impl ClientCertVerifier for Expect {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        public: &CertificateDer,
        _: &[CertificateDer],
        _: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        self.check(public).map(|()| ClientCertVerified::assertion())
    }

    signatures!();
}

trait Stream: Read + Write + Send {
    /// Says that nothing more will be written.
    fn goodbye(&mut self);
    /// The connection below.
    fn socket(&self) -> &TcpStream;
}

macro_rules! streams {
    ($($connection:ty),*) => {$(
        impl Stream for StreamOwned<$connection, TcpStream> {
            fn goodbye(&mut self) {
                self.conn.send_close_notify();
                let _ = self.flush();
            }

            fn socket(&self) -> &TcpStream {
                &self.sock
            }
        }
    )*};
}

streams!(ClientConnection, ServerConnection);

pub struct Channel {
    stream: Box<dyn Stream>,
    pub peer: Key,
    /// In this same machine, where packing would take longer than it saves.
    near: bool,
}

/// What a machine needs to receive calls.
#[derive(Clone)]
pub struct Host(Arc<ServerConfig>);

impl Host {
    pub fn new(identity: &Identity) -> Result<Self> {
        let resolver = AlwaysResolvesServerRawPublicKeys::new(identity.certified.clone());
        let mut config = ServerConfig::builder_with_provider(default_provider().into())
            .with_protocol_versions(&[&TLS13])?
            .with_client_cert_verifier(Arc::new(Expect(None)))
            .with_cert_resolver(Arc::new(resolver));
        // A resumed session would skip the proof that the other side has its key.
        config.send_tls13_tickets = 0;
        Ok(Self(Arc::new(config)))
    }

    pub fn answer(&self, mut socket: TcpStream) -> Result<Channel> {
        prepare(&socket)?;
        let mut tls = ServerConnection::new(self.0.clone())?;
        while tls.is_handshaking() {
            tls.complete_io(&mut socket)?;
        }
        let peer = tls.peer_certificates().and_then(|public| key_of(public.first()?));
        let peer = peer.ok_or("the other side showed no key")?;
        Channel::ready(StreamOwned::new(tls, socket), peer)
    }
}

fn prepare(socket: &TcpStream) -> io::Result<()> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(GREETING))?;
    socket.set_write_timeout(Some(SILENCE))
}

impl Channel {
    /// Calls a machine, and hangs up if it is not the one with that key. If there are several
    /// ways to it, with commas, the first that answers.
    pub fn call(address: &str, identity: &Identity, peer: Key) -> Result<Self> {
        let mut last = address;
        if let Some((nearer, rest)) = address.rsplit_once(',') {
            for way in nearer.split(',') {
                if let Ok(channel) = Self::near(way, identity, peer) {
                    return Ok(channel);
                }
            }
            last = rest;
        }
        Self::dial(last, identity, peer, GREETING)
    }

    /// Calls one that should be very near, or nobody is there.
    pub fn near(address: &str, identity: &Identity, peer: Key) -> Result<Self> {
        Self::dial(address, identity, peer, NEAR)
    }

    fn dial(address: &str, identity: &Identity, peer: Key, patience: Duration) -> Result<Self> {
        let mut last = None;
        let socket = address
            .to_socket_addrs()
            .map_err(|error| Error::new(ErrorKind::HostUnreachable, format!("{address}: {error}")))?
            .find_map(|address| {
                TcpStream::connect_timeout(&address, patience)
                    .map_err(|error| last = Some(error))
                    .ok()
            });
        let mut socket = socket.ok_or_else(|| match last {
            Some(error) => Error::new(error.kind(), format!("{address}: {error}")),
            None => Error::other(format!("{address}: the name has no address")),
        })?;
        prepare(&socket)?;
        let resolver = AlwaysResolvesClientRawPublicKeys::new(identity.certified.clone());
        let mut config = ClientConfig::builder_with_provider(default_provider().into())
            .with_protocol_versions(&[&TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Expect(Some(peer))))
            .with_client_cert_resolver(Arc::new(resolver));
        config.resumption = Resumption::disabled();
        let mut tls = ClientConnection::new(Arc::new(config), ServerName::try_from("sobras")?)?;
        while tls.is_handshaking() {
            tls.complete_io(&mut socket).map_err(|error| {
                let key = peer.short();
                let text = format!("{address} did not prove that it has the key {key}: {error}");
                Error::new(error.kind(), text)
            })?;
        }
        Self::ready(StreamOwned::new(tls, socket), peer)
    }

    fn ready(stream: impl Stream + 'static, peer: Key) -> Result<Self> {
        let socket = stream.socket();
        socket.set_read_timeout(Some(SILENCE))?;
        let near = socket.peer_addr()?.ip() == socket.local_addr()?.ip();
        Ok(Self { stream: Box::new(stream), peer, near })
    }

    /// From now on it may be silent for as long as it wants: what goes through it is of
    /// others. Returns the connection, to cut it.
    pub fn endless(&self) -> io::Result<TcpStream> {
        let socket = self.stream.socket();
        socket.set_read_timeout(None)?;
        socket.set_write_timeout(None)?;
        socket.try_clone()
    }

    /// The bytes as they are, for who speaks something else.
    pub fn raw(&mut self) -> &mut (impl Read + Write + Send) {
        &mut self.stream
    }

    pub fn hang_up(&mut self) {
        self.stream.goodbye();
    }

    pub fn send(&mut self, message: &impl Serialize) -> Result<()> {
        let mut frame = vec![0; 4];
        serde_json::to_writer(&mut frame, message)?;
        let length = frame.len() - 4;
        if length > LARGEST_MESSAGE {
            return Err("the message is too long".into());
        }
        frame[..4].copy_from_slice(&(length as u32).to_le_bytes());
        self.stream.write_all(&frame)?;
        Ok(self.stream.flush()?)
    }

    pub fn receive<T: DeserializeOwned>(&mut self) -> Result<T> {
        let mut length = [0; 4];
        self.stream.read_exact(&mut length)?;
        let length = u32::from_le_bytes(length) as usize;
        if length > LARGEST_MESSAGE {
            return Err("the message is too long".into());
        }
        // Grows with what arrives, and not with what was announced.
        let mut frame = Vec::new();
        (&mut self.stream).take(length as u64).read_to_end(&mut frame)?;
        if frame.len() < length {
            return Err(Error::from(ErrorKind::UnexpectedEof).into());
        }
        Ok(serde_json::from_slice(&frame)?)
    }

    /// Sends `size` bytes in chunks, each one with its length before it.
    pub fn send_bytes(&mut self, mut from: impl Read, size: u64) -> Result<()> {
        let mut packer = match self.near || size < WORTH_PACKING {
            true => None,
            false => Some(Compressor::new(1)?),
        };
        let mut chunk = vec![0; HEAD + CHUNK.min(size as usize)];
        let mut packed = Vec::new();
        let (mut left, mut skip) = (size, 0);
        while left > 0 {
            let end = HEAD + left.min(CHUNK as u64) as usize;
            from.read_exact(&mut chunk[HEAD..end])
                .map_err(|error| format!("the file changed while it was sent: {error}"))?;
            left -= (end - HEAD) as u64;
            if let (Some(packer), 0) = (&mut packer, skip) {
                packed.resize(HEAD + compress_bound(end - HEAD), 0);
                let length = packer.compress_to_buffer(&chunk[HEAD..end], &mut packed[HEAD..])?;
                if length < (end - HEAD) / 10 * 9 {
                    packed[..HEAD].copy_from_slice(&(length as u32 | PACKED).to_le_bytes());
                    self.stream.write_all(&packed[..HEAD + length])?;
                    continue;
                }
                skip = UNPACKED;
            }
            skip = skip.saturating_sub(1);
            chunk[..HEAD].copy_from_slice(&((end - HEAD) as u32).to_le_bytes());
            self.stream.write_all(&chunk[..end])?;
        }
        Ok(self.stream.flush()?)
    }

    pub fn receive_bytes(&mut self, mut to: impl Write, size: u64) -> Result<()> {
        let room = CHUNK.min(size as usize);
        let (mut chunk, mut packed, mut unpacker) = (vec![0; room], Vec::new(), None);
        let mut left = size;
        while left > 0 {
            let mut head = [0; HEAD];
            self.stream.read_exact(&mut head)?;
            let head = u32::from_le_bytes(head);
            let length = (head & !PACKED) as usize;
            if length > room {
                return Err("a chunk is too long".into());
            }
            let bytes = if head & PACKED == 0 {
                self.stream.read_exact(&mut chunk[..length])?;
                length
            } else {
                packed.resize(length, 0);
                self.stream.read_exact(&mut packed)?;
                let unpacker = match &mut unpacker {
                    Some(unpacker) => unpacker,
                    none => none.insert(Decompressor::new()?),
                };
                unpacker.decompress_to_buffer(&packed, &mut chunk[..])?
            };
            if bytes == 0 || bytes as u64 > left {
                return Err("more bytes arrived than were promised".into());
            }
            to.write_all(&chunk[..bytes])?;
            left -= bytes as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use crate::identity::tests::Folder;

    fn identity() -> Identity {
        Identity::open(&Folder::new().0).unwrap()
    }

    /// Answers one call: says who it was, and returns what it is sent.
    fn echo(identity: &Identity) -> (String, thread::JoinHandle<Result<Key>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let host = Host::new(identity).unwrap();
        let answer = thread::spawn(move || {
            let mut channel = host.answer(listener.accept()?.0)?;
            let size: u64 = channel.receive()?;
            let mut bytes = Vec::new();
            channel.receive_bytes(&mut bytes, size)?;
            channel.send_bytes(bytes.as_slice(), size)?;
            Ok(channel.peer)
        });
        (address, answer)
    }

    #[test]
    fn both_sides_know_who_they_speak_to() {
        let (server, client) = (identity(), identity());
        let (address, answer) = echo(&server);
        let mut channel = Channel::call(&address, &client, server.key).unwrap();
        let sent: Vec<u8> = (0..3_000_000u32).map(|number| (number / 7) as u8).collect();
        channel.send(&(sent.len() as u64)).unwrap();
        channel.send_bytes(sent.as_slice(), sent.len() as u64).unwrap();
        let mut back = Vec::new();
        channel.receive_bytes(&mut back, sent.len() as u64).unwrap();
        assert!(back == sent);
        assert_eq!(answer.join().unwrap().unwrap(), client.key);
    }

    #[test]
    fn what_travels_far_is_packed_and_comes_out_the_same() {
        let (server, client) = (identity(), identity());
        // Text, noise, and text again, with a last chunk that is not whole.
        let mut noise = 1u32;
        let mut noise = || {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            noise as u8
        };
        let text = |count: usize| (0..count).map(|at| (at / 1000) as u8);
        let sent: Vec<u8> = text(CHUNK)
            .chain((0..3 * CHUNK).map(|_| noise()))
            .chain(text(20 * CHUNK + 5))
            .collect();
        for sent in [&sent[..], &sent[..WORTH_PACKING as usize], &[]] {
            let (address, answer) = echo(&server);
            let mut channel = Channel::call(&address, &client, server.key).unwrap();
            assert!(channel.near);
            channel.near = false;
            channel.send(&(sent.len() as u64)).unwrap();
            channel.send_bytes(sent, sent.len() as u64).unwrap();
            let mut back = Vec::new();
            channel.receive_bytes(&mut back, sent.len() as u64).unwrap();
            assert!(back == sent);
            answer.join().unwrap().unwrap();
        }
    }

    #[test]
    fn a_chunk_that_lies_about_its_length_is_an_error() {
        struct Fake(io::Cursor<Vec<u8>>);
        impl Read for Fake {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                self.0.read(bytes)
            }
        }
        impl Stream for Fake {
            fn goodbye(&mut self) {}

            fn socket(&self) -> &TcpStream {
                unreachable!("nobody asks for it")
            }
        }
        impl Write for Fake {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let bomb = zstd::bulk::compress(&[0; 5000], 1).unwrap();
        let packed = [&(bomb.len() as u32 | PACKED).to_le_bytes()[..], &bomb].concat();
        let long = [&u32::MAX.to_le_bytes()[..], &[0; 100]].concat();
        let none = vec![0; 100];
        for bytes in [packed, long, none] {
            let stream = Box::new(Fake(io::Cursor::new(bytes)));
            let mut channel = Channel { stream, peer: identity().key, near: false };
            let mut to = Vec::new();
            assert!(channel.receive_bytes(&mut to, 4000).is_err() && to.is_empty());
        }
    }

    #[test]
    fn an_impostor_is_hung_up_on() {
        let (impostor, client, expected) = (identity(), identity(), identity().key);
        let (address, answer) = echo(&impostor);
        assert!(Channel::call(&address, &client, expected).is_err());
        assert!(answer.join().unwrap().is_err());
    }

    #[test]
    fn of_several_ways_it_takes_the_first_that_has_the_key() {
        let (impostor, server, client) = (identity(), identity(), identity());
        let (wrong, _) = echo(&impostor);
        let (right, answer) = echo(&server);
        let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let ways = format!("{free},{wrong},{right}");
        let mut channel = Channel::call(&ways, &client, server.key).unwrap();
        assert_eq!(channel.peer, server.key);
        channel.send(&0u64).unwrap();
        assert_eq!(answer.join().unwrap().unwrap(), client.key);
    }

    #[test]
    fn a_stranger_without_tls_gets_nothing() {
        let (address, answer) = echo(&identity());
        TcpStream::connect(address).unwrap().write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        assert!(answer.join().unwrap().is_err());
    }
}
