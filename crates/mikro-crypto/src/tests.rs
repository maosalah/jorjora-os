//! Known-answer tests against published vectors (FIPS 180-4, RFC 4231, 5869,
//! 7914, 8439, FIPS 197, GCM spec / SP 800-38D, IEEE 1619, RFC 7748, 8032,
//! 6979) plus OpenSSL-generated RSA/ECDSA/ECDH cross-checks.

extern crate std;
use std::vec::Vec;

use crate::*;

fn h(s: &str) -> Vec<u8> {
    let s: Vec<u8> = s.bytes().filter(|c| c.is_ascii_hexdigit()).collect();
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(core::str::from_utf8(&s[2 * i..2 * i + 2]).unwrap(), 16).unwrap())
        .collect()
}

fn a32(v: &[u8]) -> [u8; 32] {
    v.try_into().unwrap()
}

// ── SHA-2 (FIPS 180-4 / NIST CSRC examples) ─────────────────────────────────

#[test]
fn sha256_vectors() {
    assert_eq!(sha256(b"abc").to_vec(), h("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
    assert_eq!(sha256(b"").to_vec(), h("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"));
    assert_eq!(
        sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").to_vec(),
        h("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1")
    );
    let mut s = Sha256::new();
    for _ in 0..1000 {
        s.update(&[b'a'; 1000]);
    }
    assert_eq!(s.finalize().to_vec(), h("cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"));
}

#[test]
fn sha512_384_vectors() {
    assert_eq!(
        sha512(b"abc").to_vec(),
        h("ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f")
    );
    assert_eq!(
        sha512(b"").to_vec(),
        h("cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e")
    );
    assert_eq!(
        sha384(b"abc").to_vec(),
        h("cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7")
    );
    assert_eq!(
        sha384(b"").to_vec(),
        h("38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b")
    );
    let m = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
    assert_eq!(
        sha512(m).to_vec(),
        h("8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909")
    );
    assert_eq!(
        sha384(m).to_vec(),
        h("09330c33f71147e83d192fc782cd1b4753111b173b3b05d22fa08086e3b0f712fcc7c71a557e2db966c3e9fa91746039")
    );
    // Streaming in odd chunk sizes matches one-shot.
    let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
    let mut s = Sha384::new();
    for c in data.chunks(7) {
        s.update(c);
    }
    assert_eq!(s.finalize(), sha384(&data));
}

// ── HMAC (RFC 4231) ─────────────────────────────────────────────────────────

#[test]
fn hmac_rfc4231() {
    let key = [0x0bu8; 20];
    assert_eq!(hmac_sha256(&key, b"Hi There").to_vec(), h("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"));
    let (o, n) = HashAlg::Sha384.hmac(&key, &[b"Hi There"]);
    assert_eq!(o[..n].to_vec(), h("afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59cfaea9ea9076ede7f4af152e8b2fa9cb6"));
    let (o, n) = HashAlg::Sha512.hmac(&key, &[b"Hi ", b"There"]);
    assert_eq!(
        o[..n].to_vec(),
        h("87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cdedaa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854")
    );
    assert_eq!(
        hmac_sha256(b"Jefe", b"what do ya want for nothing?").to_vec(),
        h("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
    );
    // Test case 6: key longer than the block size.
    assert_eq!(
        hmac_sha256(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First").to_vec(),
        h("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54")
    );
}

// ── HKDF (RFC 5869) ─────────────────────────────────────────────────────────

#[test]
fn hkdf_rfc5869() {
    let ikm = [0x0bu8; 22];
    let salt = h("000102030405060708090a0b0c");
    let info = h("f0f1f2f3f4f5f6f7f8f9");
    let mut prk = [0u8; 32];
    hkdf_extract::<Sha256>(&salt, &ikm, &mut prk);
    assert_eq!(prk.to_vec(), h("077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5"));
    let mut okm = [0u8; 42];
    assert!(hkdf_expand::<Sha256>(&prk, &info, &mut okm));
    assert_eq!(
        okm.to_vec(),
        h("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865")
    );
    // Test case 3: empty salt and info.
    let mut prk = [0u8; 32];
    hkdf_extract::<Sha256>(&[], &ikm, &mut prk);
    assert_eq!(prk.to_vec(), h("19ef24a32c717b167f33a91d6f648bdf96596776afdb6377ac434c1c293ccb04"));
    let mut okm = [0u8; 42];
    hkdf_expand::<Sha256>(&prk, &[], &mut okm);
    assert_eq!(
        okm.to_vec(),
        h("8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8")
    );
}

// ── PBKDF2 (RFC 7914 §11) ───────────────────────────────────────────────────

#[test]
fn pbkdf2_rfc7914() {
    let mut out = [0u8; 64];
    pbkdf2_hmac_sha256(b"passwd", b"salt", 1, &mut out);
    assert_eq!(
        out.to_vec(),
        h("55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc49ca9cccf179b645991664b39d77ef317c71b845b1e30bd509112041d3a19783")
    );
    pbkdf2_hmac_sha256(b"Password", b"NaCl", 80000, &mut out);
    assert_eq!(
        out.to_vec(),
        h("4ddcd8f60b98be21830cee5ef22701f9641a4418d04c0414aeff08876b34ab56a1d425a1225833549adb841b51c9b3176a272bdebba1d078478f62b397f33c8d")
    );
}

// ── ChaCha20 / Poly1305 / AEAD (RFC 8439) ───────────────────────────────────

const SUNSCREEN: &[u8] = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

#[test]
fn chacha20_rfc8439() {
    let key = a32(&h("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"));
    let nonce: [u8; 12] = h("000000000000004a00000000").try_into().unwrap();
    let mut buf = SUNSCREEN.to_vec();
    chacha::chacha20_xor(&key, 1, &nonce, &mut buf);
    assert_eq!(
        buf,
        h("6e2e359a2568f98041ba0728dd0d6981e97e7aec1d4360c20a27afccfd9fae0bf91b65c5524733ab8f593dabcd62b3571639d624e65152ab8f530c359f0861d807ca0dbf500d6a6156a38e088a22b65e52bc514d16ccf806818ce91ab77937365af90bbf74a35be6b40b8eedf2785e42874d")
    );
}

#[test]
fn poly1305_rfc8439() {
    let key = a32(&h("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b"));
    assert_eq!(chacha::poly1305(&key, b"Cryptographic Forum Research Group").to_vec(), h("a8061dc1305136c6c22b8baf0c0127a9"));
}

#[test]
fn chacha20poly1305_rfc8439() {
    let key = a32(&h("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f"));
    let nonce: [u8; 12] = h("070000004041424344454647").try_into().unwrap();
    let aad = h("50515253c0c1c2c3c4c5c6c7");
    let mut buf = SUNSCREEN.to_vec();
    let tag = chacha20poly1305_seal(&key, &nonce, &aad, &mut buf);
    assert_eq!(
        buf,
        h("d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc3ff4def08e4b7a9de576d26586cec64b6116")
    );
    assert_eq!(tag.to_vec(), h("1ae10b594f09e26a7e902ecbd0600691"));
    let mut bad = tag;
    bad[0] ^= 1;
    let snapshot = buf.clone();
    assert!(!chacha20poly1305_open(&key, &nonce, &aad, &mut buf, &bad));
    assert_eq!(buf, snapshot);
    assert!(chacha20poly1305_open(&key, &nonce, &aad, &mut buf, &tag));
    assert_eq!(buf, SUNSCREEN);
}

// ── AES (FIPS 197) ──────────────────────────────────────────────────────────

fn ref_sbox(x: u8) -> u8 {
    fn gmul(mut a: u8, mut b: u8) -> u8 {
        let mut p = 0;
        while b != 0 {
            if b & 1 != 0 {
                p ^= a;
            }
            let hi = a & 0x80;
            a <<= 1;
            if hi != 0 {
                a ^= 0x1b;
            }
            b >>= 1;
        }
        p
    }
    let inv = if x == 0 { 0 } else { (1..=255u8).find(|&y| gmul(x, y) == 1).unwrap() };
    let mut s = inv;
    let mut r = inv;
    for _ in 0..4 {
        r = r.rotate_left(1);
        s ^= r;
    }
    s ^ 0x63
}

#[test]
fn aes_sbox_exhaustive() {
    for x in 0..=255u8 {
        let s = ref_sbox(x);
        assert_eq!(aes::sbox_for_test(x), s, "sbox({x:#x})");
        assert_eq!(aes::inv_sbox_for_test(s), x, "inv_sbox({s:#x})");
    }
}

#[test]
fn aes_fips197() {
    let pt: [u8; 16] = h("00112233445566778899aabbccddeeff").try_into().unwrap();
    let a = aes::Aes::new(&h("000102030405060708090a0b0c0d0e0f")).unwrap();
    let mut b = pt;
    a.encrypt_block(&mut b);
    assert_eq!(b.to_vec(), h("69c4e0d86a7b0430d8cdb78070b4c55a"));
    a.decrypt_block(&mut b);
    assert_eq!(b, pt);
    let a = aes::Aes::new(&h("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")).unwrap();
    let mut b = pt;
    a.encrypt_block(&mut b);
    assert_eq!(b.to_vec(), h("8ea2b7ca516745bfeafc49904b496089"));
    a.decrypt_block(&mut b);
    assert_eq!(b, pt);
    // FIPS 197 Appendix B.
    let a = aes::Aes::new(&h("2b7e151628aed2a6abf7158809cf4f3c")).unwrap();
    let mut b: [u8; 16] = h("3243f6a8885a308d313198a2e0370734").try_into().unwrap();
    a.encrypt_block(&mut b);
    assert_eq!(b.to_vec(), h("3925841d02dc09fbdc118597196a0b32"));
}

// ── AES-GCM (McGrew–Viega GCM spec test cases, as in SP 800-38D CAVP) ───────

#[test]
fn aes_gcm_vectors() {
    // Test case 2.
    let g = AesGcm::new(&[0u8; 16]).unwrap();
    let mut buf = [0u8; 16];
    let tag = g.seal(&[0u8; 12], &[], &mut buf);
    assert_eq!(buf.to_vec(), h("0388dace60b6a392f328c2b971b2fe78"));
    assert_eq!(tag.to_vec(), h("ab6e47d42cec13bdf53a67b21257bddf"));

    // Test case 4 (AES-128, with AAD, partial block).
    let iv: [u8; 12] = h("cafebabefacedbaddecaf888").try_into().unwrap();
    let pt = h("d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39");
    let aad = h("feedfacedeadbeeffeedfacedeadbeefabaddad2");
    let g = AesGcm::new(&h("feffe9928665731c6d6a8f9467308308")).unwrap();
    let mut buf = pt.clone();
    let tag = g.seal(&iv, &aad, &mut buf);
    assert_eq!(
        buf,
        h("42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091")
    );
    assert_eq!(tag.to_vec(), h("5bc94fbc3221a5db94fae95ae7121a47"));
    assert!(g.open(&iv, &aad, &mut buf, &tag));
    assert_eq!(buf, pt);

    // Test case 16 (AES-256, with AAD).
    let g = AesGcm::new(&h("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308")).unwrap();
    let mut buf = pt.clone();
    let tag = g.seal(&iv, &aad, &mut buf);
    assert_eq!(
        buf,
        h("522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662")
    );
    assert_eq!(tag.to_vec(), h("76fc6ece0f4e1768cddf8853bb2d551b"));
    let mut t2 = tag;
    t2[15] ^= 0x80;
    assert!(!g.open(&iv, &aad, &mut buf, &t2));
}

// ── AES-XTS (IEEE 1619-2007 Annex B vectors 1, 2, 10) ───────────────────────

#[test]
fn aes_xts_ieee1619() {
    let x = Xts::new(&[0u8; 16], &[0u8; 16]).unwrap();
    let mut buf = [0u8; 32];
    x.encrypt_unit(&mut buf, 0);
    assert_eq!(buf.to_vec(), h("917cf69ebd68b2ec9b9fe9a3eadda692cd43d2f59598ed858c02c2652fbf922e"));
    x.decrypt_unit(&mut buf, 0);
    assert_eq!(buf, [0u8; 32]);

    let x = Xts::new(&[0x11; 16], &[0x22; 16]).unwrap();
    let mut buf = [0x44u8; 32];
    x.encrypt_unit(&mut buf, 0x3333333333);
    assert_eq!(buf.to_vec(), h("c454185e6a16936e39334038acef838bfb186fff7480adc4289382ecd6d394f0"));

    let x = Xts::new(
        &h("2718281828459045235360287471352662497757247093699959574966967627"),
        &h("3141592653589793238462643383279502884197169399375105820974944592"),
    )
    .unwrap();
    let pt: Vec<u8> = (0..512).map(|i| i as u8).collect();
    let mut buf = pt.clone();
    x.encrypt_unit(&mut buf, 0xff);
    assert_eq!(
        buf,
        h("1c3b3a102f770386e4836c99e370cf9bea00803f5e482357a4ae12d414a3e63b5d31e276f8fe4a8d66b317f9ac683f44680a86ac35adfc3345befecb4bb188fd5776926c49a3095eb108fd1098baec70aaa66999a72a82f27d848b21d4a741b0c5cd4d5fff9dac89aeba122961d03a757123e9870f8acf1000020887891429ca2a3e7a7d7df7b10355165c8b9a6d0a7de8b062c4500dc4cd120c0f7418dae3d0b5781c34803fa75421c790dfe1de1834f280d7667b327f6c8cd7557e12ac3a0f93ec05c52e0493ef31a12d3d9260f79a289d6a379bc70c50841473d1a8cc81ec583e9645e07b8d9670655ba5bbcfecc6dc3966380ad8fecb17b6ba02469a020a84e18e8f84252070c13e9f1f289be54fbc481457778f616015e1327a02b140f1505eb309326d68378f8374595c849d84f4c333ec4423885143cb47bd71c5edae9be69a2ffeceb1bec9de244fbe15992b11b77c040f12bd8f6a975a44a0f90c29a9abc3d4d893927284c58754cce294529f8614dcd2aba991925fedc4ae74ffac6e333b93eb4aff0479da9a410e4450e0dd7ae4c6e2910900575da401fc07059f645e8b7e9bfdef33943054ff84011493c27b3429eaedb4ed5376441a77ed43851ad77f16f541dfd269d50d6a5f14fb0aab1cbb4c1550be97f7ab4066193c4caa773dad38014bd2092fa755c824bb5e54c4f36ffda9fcea70b9c6e693e148c151")
    );
    x.decrypt_unit(&mut buf, 0xff);
    assert_eq!(buf, pt);
}

// ── X25519 (RFC 7748) ───────────────────────────────────────────────────────

#[test]
fn x25519_rfc7748() {
    // Arbitrary scalar/u pair cross-checked against OpenSSL `pkeyutl -derive`.
    let k = a32(&h("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4"));
    let u = a32(&h("e6db6867583030db3542b5b5a3d8c4a6c8ab4c1e1d9d24ee7e35cbc78da1f9f1"));
    assert_eq!(x25519(&k, &u).to_vec(), h("5bdbd327a10b201accc2e91e2f05240754c2e595d430ce9e14adde9760f1fa00"));
    // §6.1 Diffie-Hellman.
    let a_priv = a32(&h("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a"));
    let b_priv = a32(&h("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb"));
    let a_pub = x25519_public(&a_priv);
    let b_pub = x25519_public(&b_priv);
    assert_eq!(a_pub.to_vec(), h("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"));
    assert_eq!(b_pub.to_vec(), h("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"));
    let k = h("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
    assert_eq!(x25519(&a_priv, &b_pub).to_vec(), k);
    assert_eq!(x25519(&b_priv, &a_pub).to_vec(), k);
    // §5.2 iterated: after 1 iteration (k = u = 9).
    let mut kk = curve25519::X25519_BASEPOINT;
    let mut uu = curve25519::X25519_BASEPOINT;
    let r = x25519(&kk, &uu);
    uu = kk;
    kk = r;
    assert_eq!(kk.to_vec(), h("422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079"));
    for _ in 1..1000 {
        let r = x25519(&kk, &uu);
        uu = kk;
        kk = r;
    }
    assert_eq!(kk.to_vec(), h("684cf59ba83309552800ef566f2f4d3c1c3887c49360e3875f2eb94d99532c51"));
}

// ── Ed25519 (RFC 8032 §7.1) ─────────────────────────────────────────────────

#[test]
fn ed25519_rfc8032() {
    let pk = a32(&h("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"));
    let sig: [u8; 64] = h("e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b").try_into().unwrap();
    assert!(ed25519_verify(&pk, b"", &sig));
    assert!(!ed25519_verify(&pk, b"x", &sig));
    let pk = a32(&h("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"));
    let sig: [u8; 64] = h("92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00").try_into().unwrap();
    assert!(ed25519_verify(&pk, &[0x72], &sig));
    let mut bad = sig;
    bad[63] ^= 0x01;
    assert!(!ed25519_verify(&pk, &[0x72], &bad));
}

// ── P-256 / P-384 ───────────────────────────────────────────────────────────

#[test]
fn p256_ecdsa_rfc6979() {
    let c = ec::p256();
    let mut pk = h("04");
    pk.extend(h("60FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB6"));
    pk.extend(h("7903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299"));
    let hash = sha256(b"sample");
    let r = h("EFD48B2AACB6A8FD1140DD9CD45E81D69D2C877B56AAF991C34D0EA84EAF3716");
    let s = h("F7CB1C942D657C41D436C7A1B6E29F65F3E900DBB9AFF4064DC4AB2F843ACDA8");
    assert!(c.ecdsa_verify(&pk, &hash, &r, &s));
    assert!(!c.ecdsa_verify(&pk, &sha256(b"samplf"), &r, &s));
    // Private key x from RFC 6979 A.2.5 reproduces the public key.
    let x = h("C9AFA9D845BA75166B5C215767B1D6934E50C3DB36E89B127B8A622B120F6721");
    let mut out = [0u8; 65];
    assert!(c.public_key(&x, &mut out));
    assert_eq!(out.to_vec(), pk);
}

#[test]
fn p384_ecdsa_rfc6979() {
    let c = ec::p384();
    let mut pk = h("04");
    pk.extend(h("EC3A4E415B4E19A4568618029F427FA5DA9A8BC4AE92E02E06AAE5286B300C64DEF8F0EA9055866064A254515480BC13"));
    pk.extend(h("8015D9B72D7D57244EA8EF9AC0C621896708A59367F9DFB9F54CA84B3F1C9DB1288B231C3AE0D4FE7344FD2533264720"));
    let hash = sha384(b"sample");
    let r = h("94EDBB92A5ECB8AAD4736E56C691916B3F88140666CE9FA73D64C4EA95AD133C81A648152E44ACF96E36DD1E80FABE46");
    let s = h("99EF4AEB15F178CEA1FE40DB2603138F130E740A19624526203B6351D0A3A94FA329C145786E679E7B82C71A38628AC8");
    assert!(c.ecdsa_verify(&pk, &hash, &r, &s));
    assert!(!c.ecdsa_verify(&pk, &hash, &s, &r));
}

#[test]
fn ecdsa_openssl_der() {
    let msg = b"MikroOS RSA test message";
    let c = ec::p256();
    let pk = h("04cf9333d5b22a5333b9b4165e1f0b11da061022186f7c229a48b650da27bb609305d3f3d3fcd7cacd07baa51b256950eff0b31888c462a44c37906cc14cf0486c");
    let sig = h("3046022100d48022b6db864794394a9fd2d12b92808eca774c748d69b932dbbcea5d10805e022100f24b3c3e32f32de7dfa44dd6f69cd376b343bc9f19bcbbbfa25a11e7bd49c241");
    assert!(c.ecdsa_verify_der(&pk, &sha256(msg), &sig));
    let c = ec::p384();
    let pk = h("040eb1c1bb5fc98489bc9fc2a70d795ccc63778423316eeaa804382c8b6119d8f0da7700aa74731b75c4100d8c2b5174044d27aee4c159f8e313d99ee6f592f4eb5b926bcd76e6b0c009081aad5c6b7608b6df769deefccabb170742c48fa9966c");
    let sig = h("3065023001ec65a2297cd6ef55b9e4619f90fb82b33f533bea747b3c6cf4a3b20f20e1675a80c2774435742aa99f8a6184a101ce023100cf3177be9908e264dc35fd7e898930b9b404930775552efcd01a438e863172e938af61d0d5cdbca4d6b0b8aac433df2d");
    assert!(c.ecdsa_verify_der(&pk, &sha384(msg), &sig));
    assert!(!c.ecdsa_verify_der(&pk, &sha384(b"other"), &sig));
}

#[test]
fn ecdh_openssl() {
    let c = ec::p256();
    let a = h("d97c2f533534e900cbc20ad4d149bad16197c1b579dafb2dce41565a616fe671");
    let b_pub = h("04d5e06d231b4c05875799e99e209524149dbc93910f2e97ea788f391aa1b4b3c09d729e74e955834dc460ce312151bd601540503f76e95b27e76bdf9c170471df");
    let mut out = [0u8; 32];
    assert!(c.ecdh(&a, &b_pub, &mut out));
    assert_eq!(out.to_vec(), h("674a3fe7f5047466eddd6f1321e37050eed0f5716253d0a136df607893ef014e"));
    let mut a_pub = [0u8; 65];
    assert!(c.public_key(&a, &mut a_pub));
    assert_eq!(a_pub.to_vec(), h("04cf9333d5b22a5333b9b4165e1f0b11da061022186f7c229a48b650da27bb609305d3f3d3fcd7cacd07baa51b256950eff0b31888c462a44c37906cc14cf0486c"));
    // Off-curve point is rejected.
    let mut bad = b_pub.clone();
    bad[64] ^= 1;
    assert!(!c.ecdh(&a, &bad, &mut out));

    let c = ec::p384();
    let a = h("50b84cff70d9ba9222cf4d0c9051cb1a44ff42acbdad61dca7170f9110859665c4212ee5a10bc5ff824897f1496c0b09");
    let b_pub = h("044ba8bf2e708510401ac8ff1f5223251cb5d5f5f000e5cdc851983f4b9a0d6985d1f8b9578a5964797bf484f9f43b1bd019f4d09aa59212bfcbffb7577f3a290901b963b0434a4f61c55a8c3226dd563f0b3e3c8f350856ccebedc3d3b987a315");
    let mut out = [0u8; 48];
    assert!(c.ecdh(&a, &b_pub, &mut out));
    assert_eq!(out.to_vec(), h("33dc2f9b1077c8cd015bf8f7292064558401a2e149b5dc0fed737c5a12838d6a2000f432e40d86db91b7c279bac6152d"));
}

// ── RSA (OpenSSL-generated 2048-bit key) ────────────────────────────────────

const RSA_N: &str = "D10DF50C7CBF46D54F6686D1C601258D3961CDE8B696883CCAE0AAB020D4D3A52FF49590ADAA1CF9D8604AD056BEAD71EB55D45E0B301857013ECCE5828344EF11BC185CB4E2E1BD073D8CC09B0DA80E462B71080EAC8B222915612BF1BC655F04F331311DEF8C065F403D2F93E08335AC28EBE656F3D293A1E8073A1A168CD3D415587B0DC9AFC48F1298468EA64F04DC9012EC60A5008674AA0DA78961E23378C0D2436D84783F70DEF76B5173DF1AF923C8FAD31FF06ADF1D4CA53FD28277858DAD5800550D7077CE0151F3E822DB1BD19655B1351E4ED3C57754B6789F4AEAA20D377AAD612C089BB4598E4BDD5352EB929FA5711FA020A7BD406B1165AB";

#[test]
fn rsa_verify_openssl() {
    let n = h(RSA_N);
    let key = rsa::RsaPublicKey { n: &n, e: &[1, 0, 1] };
    let msg = b"MikroOS RSA test message";
    let p1 = h("3c9f64bff8053fc5da14f86162b6c15a1a75056a59e0ca3925231ce9b467b489521f73d2abd185b017c6a25927f4cbf25069c36265dd5706c72f88e6fb045c2fbdf2f34bef58d604609da39a91e81d7f6a0705785a0d3f0da837fa6503016aea2ef00db237e3e8427c464857d79671af7ae58d6fd7646d31b3ffc48ffbc8fa2b38323d95528e1e683e80e3dfe571c0c5be603220fb80690083c5e2eeebfacd45d27139acf95494a1fc4b69a48a46c98929cf565dbf7fb601508cea49953d815aeb9976e0904afc52eae7fb8ad682c223609bf06f738c1a0ec3c7206fe7d2266438076f3bf847b1c503ba635a9ea69292133c4ed11c6dab3f8a83cabe2e8a9e02");
    assert!(rsa::verify_pkcs1v15(&key, HashAlg::Sha256, &sha256(msg), &p1));
    assert!(!rsa::verify_pkcs1v15(&key, HashAlg::Sha256, &sha256(b"x"), &p1));
    let pss = h("0f3c14cde7fba1028fce1dd241f178a7c548ba1f2ef7b7c59b535326c631980f34b151e69c4979730b5ae904ba927a46ddcdbb5c11ca6616da4039bb3c37a60855c959bd851dfaf4ff150231883b2fe9bb2dcdbe985e66d07777ff54775fd9271d6199bd8bd2d1ed3f9c34328ded3e72ff855b6f68047673f417b46e2a713d9867250e54214ea2e3cc243b2e9bf3e7c2a5fbb50eeec571f3f3894b53d966829fd8e39e34712ebba674d9b01da3ca9146db1f35eabd94fb782f5959fb0085895b14bf441c58fb48d7e125f48f975a088ae4f183b10901400f0464f3db8b954c374606d68aa974b832a2025db8620c438a1c4c5c7d6c3428b5249b2171ce0fcdb5");
    assert!(rsa::verify_pss(&key, HashAlg::Sha256, &sha256(msg), &pss));
    assert!(!rsa::verify_pss(&key, HashAlg::Sha256, &sha256(msg), &p1));
    let pss384 = h("a42f740f56907006b027e16275c13bd7f7c1d574a04a84b8e00bb71da5f76328e8443fbdff3598aa428f4514980e30b61cd79bf72c8528f9a8236113e4563b784808697bbd51a94a62156705146aef0fa47624081181d2698b5f17a3ce220b7a23cab2eafa7bc0a5c70d00d1519e0af6a0ae9b505ea13cccad2d24e55182488cfcd3b23756bc9a9e140c75e935b4cfbae77097b866d076f729c6f90acbf12a677fcdb68e0ea343ebb12744e84d589f63618459db18b5ea366b676c7f57ea1cb0f810ac42855c8f932a5af603ab5238559672782c36855c64d3bff6a706dc262d3dde767f9c359ad273dc310501b38753a980497c316a71b5cbd9164e9acd66fd");
    assert!(rsa::verify_pss(&key, HashAlg::Sha384, &sha384(msg), &pss384));
    let mut bad = pss384.clone();
    bad[100] ^= 4;
    assert!(!rsa::verify_pss(&key, HashAlg::Sha384, &sha384(msg), &bad));
}

#[test]
fn ct_helpers() {
    assert!(ct_eq(b"abc", b"abc"));
    assert!(!ct_eq(b"abc", b"abd"));
    assert!(!ct_eq(b"abc", b"ab"));
}
