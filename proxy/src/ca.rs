//! Local certificate authority used by the MITM proxy.
//!
//! On first run a CA certificate/key pair is generated with `rcgen` and saved
//! as `ca.pem` / `ca.key` in the data directory. `ca.key` is always forced to
//! mode 0600. Leaf certificates are minted on demand, per SNI host, and cached
//! in memory.

use std::{
    collections::HashMap,
    fmt, fs,
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
};

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
};
use rustls::{
    crypto::ring::sign::any_supported_type,
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};

use crate::BoxError;

/// A local CA plus an in-memory cache of leaf certificates.
pub struct CertificateAuthority {
    /// CA certificate used as issuer when signing leaves.
    ca_cert: Certificate,
    ca_key: KeyPair,
    /// The trusted CA certificate exactly as persisted in `ca.pem`.
    ca_der: CertificateDer<'static>,
    ca_pem: String,
    leaves: Mutex<HashMap<String, Arc<CertifiedKey>>>,
}

impl fmt::Debug for CertificateAuthority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CertificateAuthority")
            .field("ca_pem_len", &self.ca_pem.len())
            .finish_non_exhaustive()
    }
}

impl CertificateAuthority {
    /// Loads `ca.pem`/`ca.key` from `data_dir`, generating them if missing.
    pub fn load_or_generate(data_dir: impl AsRef<Path>) -> Result<Self, BoxError> {
        let data_dir = data_dir.as_ref();
        fs::create_dir_all(data_dir)?;

        let cert_path = data_dir.join("ca.pem");
        let key_path = data_dir.join("ca.key");

        let ca_pem = if cert_path.exists() && key_path.exists() {
            fs::read_to_string(&cert_path)?
        } else {
            let mut params = CertificateParams::new(Vec::<String>::new())?;
            params.distinguished_name = DistinguishedName::new();
            params
                .distinguished_name
                .push(DnType::CommonName, "Catcord Local Proxy CA");
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.key_usages = vec![
                KeyUsagePurpose::KeyCertSign,
                KeyUsagePurpose::CrlSign,
                KeyUsagePurpose::DigitalSignature,
            ];

            let key = KeyPair::generate()?;
            let cert = params.self_signed(&key)?;
            let pem = cert.pem();

            fs::write(&cert_path, &pem)?;
            write_key_file(&key_path, &key.serialize_pem())?;
            pem
        };

        // Re-assert 0600 even for a pre-existing key file.
        restrict_key_permissions(&key_path)?;

        let ca_der = CertificateDer::from_pem_slice(ca_pem.as_bytes())?;
        let ca_params = CertificateParams::from_ca_cert_der(&ca_der)?;
        let ca_key = KeyPair::from_pem(&fs::read_to_string(&key_path)?)?;
        let ca_cert = ca_params.self_signed(&ca_key)?;

        Ok(Self {
            ca_cert,
            ca_key,
            ca_der,
            ca_pem,
            leaves: Mutex::new(HashMap::new()),
        })
    }

    /// The CA certificate in PEM form; this is what a client must trust.
    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    /// The CA certificate in DER form.
    pub fn ca_der(&self) -> CertificateDer<'static> {
        self.ca_der.clone()
    }

    /// Creates a certificate resolver that mints leaves for the SNI host.
    ///
    /// `fallback_host` is used when the client sends no SNI (for example when
    /// connecting to an IP address).
    pub fn resolver(self: &Arc<Self>, fallback_host: &str) -> Arc<dyn ResolvesServerCert> {
        Arc::new(HostResolver {
            ca: Arc::clone(self),
            fallback_host: fallback_host.to_owned(),
        })
    }

    fn leaf_for(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        let mut leaves = self.leaves.lock().expect("leaf cache poisoned");
        if let Some(leaf) = leaves.get(host) {
            return Some(Arc::clone(leaf));
        }
        match self.mint_leaf(host) {
            Ok(leaf) => {
                leaves.insert(host.to_owned(), Arc::clone(&leaf));
                Some(leaf)
            }
            Err(err) => {
                eprintln!("catcord-proxy: could not mint certificate for {host}: {err}");
                None
            }
        }
    }

    fn mint_leaf(&self, host: &str) -> Result<Arc<CertifiedKey>, BoxError> {
        let mut params = CertificateParams::new(vec![host.to_owned()])?;
        params.distinguished_name.push(DnType::CommonName, host);
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;

        let key = KeyPair::generate()?;
        let cert = params.signed_by(&key, &self.ca_cert, &self.ca_key)?;

        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let signing_key = any_supported_type(&key_der)?;

        Ok(Arc::new(CertifiedKey::new(
            vec![cert.der().clone()],
            signing_key,
        )))
    }
}

struct HostResolver {
    ca: Arc<CertificateAuthority>,
    fallback_host: String,
}

impl fmt::Debug for HostResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostResolver")
            .field("fallback_host", &self.fallback_host)
            .finish_non_exhaustive()
    }
}

impl ResolvesServerCert for HostResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let host = client_hello
            .server_name()
            .unwrap_or(self.fallback_host.as_str())
            .trim_end_matches('.');
        self.ca.leaf_for(host)
    }
}

fn write_key_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents.as_bytes())?;
    file.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn restrict_key_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
