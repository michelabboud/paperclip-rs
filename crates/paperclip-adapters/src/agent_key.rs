//! The key pair with which an agent can show that it is itself (P102; TS
//! `services/agent-identity.ts`).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use ed25519_dalek::pkcs8::spki::der::pem::LineEnding;
use ed25519_dalek::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey, KeypairBytes};
use sha2::{Digest, Sha256};

/// Which key a program has, and both of its halves. No Debug, as one is secret.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentKey {
    pub key_id: String,
    pub public_pem: String,
    pub private_pem: String,
}

impl AgentKey {
    /// The pair that these random bytes make.
    pub fn from_seed(seed: &[u8; 32]) -> Option<Self> {
        Self::of(&SigningKey::from_bytes(seed))
    }

    /// The pair of a private key.
    pub fn from_pem(private_pem: &str) -> Option<Self> {
        Self::of(&SigningKey::from_pkcs8_pem(private_pem).ok()?)
    }

    fn of(key: &SigningKey) -> Option<Self> {
        // With the public half in it, older versions of OpenSSL cannot read it.
        let private = KeypairBytes {
            secret_key: key.to_bytes(),
            public_key: None,
        };
        let public = key.verifying_key();
        let der = public.to_public_key_der().ok()?;
        let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(der.as_bytes()));
        Some(Self {
            key_id: format!("sha256:{digest}"),
            public_pem: public.to_public_key_pem(LineEnding::LF).ok()?,
            private_pem: private.to_pkcs8_pem(LineEnding::LF).ok()?.to_string(),
        })
    }

    /// All ways in which the private half can show in what a program writes: as
    /// a whole, in one line of JSON, or line by line.
    pub fn secrets(&self) -> Vec<String> {
        let pem = self.private_pem.trim();
        let mut ways = vec![pem.to_owned(), pem.replace('\n', "\\n")];
        let lines = pem.lines().filter(|line| !line.starts_with("-----"));
        ways.extend(lines.map(str::to_owned));
        ways
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8410, section 10.3, has this private key, and 10.1 its public half.
    const PRIVATE: &str = "-----BEGIN PRIVATE KEY-----\n\
        MC4CAQAwBQYDK2VwBCIEINTuctv5E1hK1bbY8fdp+K06/nwoy/HU++CXqI9EdVhC\n\
        -----END PRIVATE KEY-----\n";
    const PUBLIC: &str = "-----BEGIN PUBLIC KEY-----\n\
        MCowBQYDK2VwAyEAGb9ECWmEzf6FQbrBZ9w7lshQhqowtrbLDFw4rXAxZuE=\n\
        -----END PUBLIC KEY-----\n";

    #[test]
    fn a_key_is_written_as_others_read_it() {
        let key = AgentKey::from_pem(PRIVATE).unwrap();
        assert_eq!(key.private_pem, PRIVATE);
        assert_eq!(key.public_pem, PUBLIC);
        assert!(key.key_id.starts_with("sha256:") && key.key_id.len() == 50);
        assert!(AgentKey::from_pem(PUBLIC).is_none());
        let made = AgentKey::from_seed(&[7; 32]).unwrap();
        assert!(made == AgentKey::from_pem(&made.private_pem).unwrap());
        assert!(made.key_id != key.key_id);
        let line = "MC4CAQAwBQYDK2VwBCIEINTuctv5E1hK1bbY8fdp+K06/nwoy/HU++CXqI9EdVhC";
        assert!(key.secrets().iter().any(|one| one == line));
        assert!(key.secrets().iter().all(|one| one.contains(line)));
    }
}
