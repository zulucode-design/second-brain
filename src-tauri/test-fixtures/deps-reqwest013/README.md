# deps-reqwest013

A self-signed certificate and its **test key**, made for the Rust tests only. No system trusts
the certificate, and the key protects nothing: it is published here on purpose, so never trust
it or reuse it.

- `localhost-cert.pem`: subject `CN=localhost`, one subject alternative name `DNS:localhost`,
  `CA:FALSE`, key usage `digitalSignature`, extended key usage `serverAuth`, valid from
  2026-01-01 to 2125-12-31, so that it is refused for being self-signed rather than expired.
- `localhost-key.pem`: the test key, an ECDSA P-256 key in PKCS#8.

`tls::test_support::self_signed_server` presents them from a local TLS server built on the
`rustls` crate the app already has. The tests show that the app's clients refuse it, and how each
feature words that refusal.

Each file starts with one line of text that says what it is. PEM readers skip text outside the
`BEGIN` and `END` lines.

They were written by this program with Python's `cryptography` package 51.0.1:

```python
import datetime
from cryptography import x509
from cryptography.x509.oid import NameOID, ExtendedKeyUsageOID
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec

key = ec.generate_private_key(ec.SECP256R1())
name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "localhost")])
cert = (
    x509.CertificateBuilder()
    .subject_name(name)
    .issuer_name(name)
    .public_key(key.public_key())
    .serial_number(x509.random_serial_number())
    .not_valid_before(datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc))
    .not_valid_after(datetime.datetime(2125, 12, 31, tzinfo=datetime.timezone.utc))
    .add_extension(x509.SubjectAlternativeName([x509.DNSName("localhost")]), critical=False)
    .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
    .add_extension(x509.KeyUsage(digital_signature=True, content_commitment=False, key_encipherment=False,
        data_encipherment=False, key_agreement=False, key_cert_sign=False, crl_sign=False,
        encipher_only=False, decipher_only=False), critical=True)
    .add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH]), critical=False)
    .sign(key, hashes.SHA256())
)
with open("localhost-cert.pem", "wb") as f:
    f.write(b"Self-signed certificate for localhost, made for the Rust tests only. No system trusts it.\n")
    f.write(cert.public_bytes(serialization.Encoding.PEM))
with open("localhost-key.pem", "wb") as f:
    f.write(b"TEST KEY, made for the Rust tests only. It protects nothing and must never be trusted.\n")
    f.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
        serialization.NoEncryption()))
```
