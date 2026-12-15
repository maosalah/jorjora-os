//! Host integration tests: a real TLS 1.3 handshake against OpenSSL's
//! `s_server` (local, generated PKI) and — with `--ignored` — against public
//! HTTPS servers using the embedded root store.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mikro_tls::{Config, Error, TlsClient, Transport};

struct Tcp(TcpStream);

impl Transport for Tcp {
    fn send(&mut self, data: &[u8]) -> Result<(), Error> {
        self.0.write_all(data).map_err(|_| Error::Io)
    }
    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        self.0.read(buf).map_err(|_| Error::Io)
    }
}

fn rng(buf: &mut [u8]) -> bool {
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok()
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn openssl(args: &[&str], dir: &Path) {
    let st = Command::new("openssl").args(args).current_dir(dir).stderr(Stdio::null()).stdout(Stdio::null()).status().unwrap();
    assert!(st.success(), "openssl {:?} failed", args);
}

/// Generate a CA + localhost leaf with the given `genpkey` algorithm args.
fn pki(name: &str, alg: &[&str]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mikro-tls-test-{}-{}", name, std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let mut a = vec!["genpkey"];
    a.extend_from_slice(alg);
    let mut ca = a.clone();
    ca.extend_from_slice(&["-out", "ca.key"]);
    openssl(&ca, &dir);
    let mut lk = a.clone();
    lk.extend_from_slice(&["-out", "leaf.key"]);
    openssl(&lk, &dir);
    std::fs::write(dir.join("ca.ext"), "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n").unwrap();
    std::fs::write(dir.join("leaf.ext"), "basicConstraints=CA:FALSE\nsubjectAltName=DNS:localhost,DNS:*.mikro.test,IP:127.0.0.1\n").unwrap();
    openssl(&["req", "-new", "-key", "ca.key", "-subj", "/CN=MikroOS Test CA", "-out", "ca.csr"], &dir);
    openssl(&["x509", "-req", "-in", "ca.csr", "-key", "ca.key", "-days", "30", "-extfile", "ca.ext", "-out", "ca.pem"], &dir);
    openssl(&["x509", "-in", "ca.pem", "-outform", "DER", "-out", "ca.der"], &dir);
    openssl(&["req", "-new", "-key", "leaf.key", "-subj", "/CN=localhost", "-out", "leaf.csr"], &dir);
    openssl(
        &["x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-days", "30", "-extfile", "leaf.ext", "-out", "leaf.pem"],
        &dir,
    );
    dir
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(dir: &Path, port: u16, extra: &[&str]) -> Server {
    let p = port.to_string();
    let mut args = vec!["s_server", "-accept", &p, "-cert", "leaf.pem", "-key", "leaf.key", "-cert_chain", "ca.pem", "-tls1_3", "-www", "-quiet"];
    args.extend_from_slice(extra);
    let child = Command::new("openssl").args(&args).current_dir(dir).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            // That probe consumed one accept; s_server keeps serving.
            return Server(child);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("s_server did not start");
}

fn fetch(port: u16, host: &str, roots: &[&[u8]], verify: bool) -> Result<(String, mikro_tls::SessionInfo), Error> {
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let cfg = Config { roots, now: Some(now()), verify };
    let mut c = TlsClient::connect(Tcp(s), host, &cfg, &mut rng)?;
    c.write(b"GET / HTTP/1.0\r\n\r\n")?;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = c.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok((String::from_utf8_lossy(&out).into_owned(), c.info().clone()))
}

fn check(name: &str, alg: &[&str], port: u16, cases: &[(&str, &str)]) {
    let dir = pki(name, alg);
    let ca = std::fs::read(dir.join("ca.der")).unwrap();
    let roots: [&[u8]; 1] = [&ca];
    for (i, (suite, group)) in cases.iter().enumerate() {
        let port = port + i as u16;
        let _srv = serve(&dir, port, &["-ciphersuites", suite, "-groups", group]);
        let (body, info) = fetch(port, "localhost", &roots, true).unwrap_or_else(|e| panic!("{name} {suite} {group}: {e:?}"));
        assert!(body.starts_with("HTTP/1.0 200 ok"), "{name}: unexpected body {body:.80}");
        assert_eq!(info.suite, *suite);
        assert!(info.verified);
        eprintln!("ok: {name} {} {} sig={:#06x}", info.suite, info.group, info.sig_scheme);
    }
}

#[test]
fn openssl_ecdsa_p256() {
    check(
        "p256",
        &["-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256"],
        24431,
        &[
            ("TLS_AES_128_GCM_SHA256", "X25519"),
            ("TLS_CHACHA20_POLY1305_SHA256", "P-256"),
            ("TLS_AES_256_GCM_SHA384", "X25519"),
        ],
    );
}

#[test]
fn openssl_ecdsa_p384() {
    check("p384", &["-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-384"], 24441, &[("TLS_AES_256_GCM_SHA384", "P-256")]);
}

#[test]
fn openssl_rsa_pss() {
    check(
        "rsa",
        &["-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"],
        24451,
        &[("TLS_AES_128_GCM_SHA256", "X25519"), ("TLS_CHACHA20_POLY1305_SHA256", "P-256")],
    );
}

#[test]
fn openssl_ed25519() {
    check("ed25519", &["-algorithm", "ED25519"], 24461, &[("TLS_CHACHA20_POLY1305_SHA256", "X25519")]);
}

#[test]
fn openssl_hrr_and_negative_cases() {
    let dir = pki("neg", &["-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256"]);
    let ca = std::fs::read(dir.join("ca.der")).unwrap();
    let roots: [&[u8]; 1] = [&ca];
    // Wrong host name.
    let _s1 = serve(&dir, 24471, &[]);
    assert_eq!(fetch(24471, "evil.example", &roots, true).unwrap_err(), Error::HostnameMismatch);
    // Wildcard SAN.
    assert!(fetch(24471, "www.mikro.test", &roots, true).is_ok());
    assert_eq!(fetch(24471, "a.b.mikro.test", &roots, true).unwrap_err(), Error::HostnameMismatch);
    // IP SAN (no SNI sent for IP literals).
    assert!(fetch(24471, "127.0.0.1", &roots, true).is_ok());
    // Untrusted root (embedded store does not contain the test CA).
    let embedded = mikro_tls::roots::root_ders();
    assert_eq!(fetch(24471, "localhost", &embedded, true).unwrap_err(), Error::UnknownIssuer);
    // ...but works with verification disabled.
    assert!(fetch(24471, "localhost", &embedded, false).is_ok());
    // Path validation directly: expiry and a corrupted signature.
    openssl(&["x509", "-in", "leaf.pem", "-outform", "DER", "-out", "leaf.der"], &dir);
    let leaf = std::fs::read(dir.join("leaf.der")).unwrap();
    let chain: [&[u8]; 2] = [&leaf, &ca];
    assert!(mikro_tls::x509::verify_chain(&chain, &roots, "localhost", Some(now())).is_ok());
    assert_eq!(
        mikro_tls::x509::verify_chain(&chain, &roots, "localhost", Some(now() + 400 * 86400)).err(),
        Some(Error::CertificateExpired)
    );
    let mut bad = leaf.clone();
    let n = bad.len();
    bad[n - 5] ^= 0x01; // inside the signature value
    let chain: [&[u8]; 1] = [&bad];
    assert!(mikro_tls::x509::verify_chain(&chain, &roots, "localhost", Some(now())).is_err());
    // No common group (server insists on P-384) → handshake failure.
    let _s2 = serve(&dir, 24472, &["-groups", "P-384"]);
    assert!(fetch(24472, "localhost", &roots, true).is_err());
    // `-stateless` forces a HelloRetryRequest carrying a cookie.
    let _s3 = serve(&dir, 24473, &["-stateless"]);
    let (body, _) = fetch(24473, "localhost", &roots, true).expect("HRR + cookie");
    assert!(body.starts_with("HTTP/1.0 200 ok"));
}

fn fetch_public(host: &str) -> Result<mikro_tls::SessionInfo, Error> {
    use std::net::ToSocketAddrs;
    let addr = (host, 443).to_socket_addrs().unwrap().find(|a| a.is_ipv4()).unwrap();
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let roots = mikro_tls::roots::root_ders();
    let cfg = Config { roots: &roots, now: Some(now()), verify: true };
    let mut c = TlsClient::connect(Tcp(s), host, &cfg, &mut rng)?;
    let req = format!("HEAD / HTTP/1.0\r\nHost: {host}\r\nUser-Agent: mikro-tls-test\r\nConnection: close\r\n\r\n");
    c.write(req.as_bytes())?;
    let mut buf = [0u8; 4096];
    let n = c.read(&mut buf)?;
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
    assert!(head.starts_with("HTTP/1."), "{host}: {head:.60}");
    Ok(c.info().clone())
}

#[test]
#[ignore = "needs Internet access"]
fn public_servers() {
    for host in [
        "example.com",
        "www.google.com",
        "github.com",
        "cloudflare.com",
        "letsencrypt.org",
        "en.wikipedia.org",
        "www.rust-lang.org",
        "www.amazon.com",
        "www.microsoft.com",
    ] {
        match fetch_public(host) {
            Ok(i) => eprintln!(
                "ok: {host:22} {} {} sig={:#06x} chain={} root={}",
                i.suite, i.group, i.sig_scheme, i.chain_len, i.root
            ),
            Err(e) => panic!("{host}: {e:?}"),
        }
    }
}
