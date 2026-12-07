use base64::Engine;
use rand::Rng;
use sha2::{Digest as Sha2Digest, Sha256};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub enum AuthChallenge {
    Basic {
        realm: Option<String>,
    },
    Digest(DigestChallenge),
}

#[derive(Debug, Clone)]
pub struct DigestChallenge {
    pub realm: String,
    pub nonce: String,
    pub qop: Option<String>,
    pub opaque: Option<String>,
    pub algorithm: DigestAlgorithm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestAlgorithm {
    Md5,
    Sha256,
}

#[derive(Debug, Clone)]
pub struct DigestState {
    pub challenge: DigestChallenge,
    pub nc: u32,
}

impl DigestState {
    pub fn new(challenge: DigestChallenge) -> Self {
        Self { challenge, nc: 0 }
    }

    pub fn build_header(
        &mut self,
        username: &str,
        password: &str,
        method: &str,
        uri: &str,
    ) -> String {
        self.nc = self.nc.wrapping_add(1);
        if self.nc == 0 {
            self.nc = 1;
        }
        let nc_hex = format!("{:08x}", self.nc);
        let cnonce = generate_cnonce();

        let ha1 = hash_hex(
            self.challenge.algorithm,
            &format!("{}:{}:{}", username, self.challenge.realm, password),
        );
        let ha2 = hash_hex(self.challenge.algorithm, &format!("{}:{}", method, uri));

        let qop_selected = self.challenge.qop.as_deref().and_then(|q| {
            q.split(',')
                .map(|s| s.trim())
                .find(|&opt| opt.eq_ignore_ascii_case("auth"))
        });

        let response = if let Some(qop) = qop_selected {
            hash_hex(
                self.challenge.algorithm,
                &format!(
                    "{}:{}:{}:{}:{}:{}",
                    ha1, self.challenge.nonce, nc_hex, cnonce, qop, ha2
                ),
            )
        } else {
            hash_hex(
                self.challenge.algorithm,
                &format!("{}:{}:{}", ha1, self.challenge.nonce, ha2),
            )
        };

        let mut parts = vec![
            format!("username=\"{}\"", escape_quoted(username)),
            format!("realm=\"{}\"", escape_quoted(&self.challenge.realm)),
            format!("nonce=\"{}\"", escape_quoted(&self.challenge.nonce)),
            format!("uri=\"{}\"", escape_quoted(uri)),
            format!("response=\"{}\"", response),
        ];

        match self.challenge.algorithm {
            DigestAlgorithm::Md5 => parts.push("algorithm=MD5".to_string()),
            DigestAlgorithm::Sha256 => parts.push("algorithm=SHA-256".to_string()),
        }

        if let Some(qop) = qop_selected {
            parts.push(format!("qop={}", qop));
            parts.push(format!("nc={}", nc_hex));
            parts.push(format!("cnonce=\"{}\"", cnonce));
        }

        if let Some(ref opaque) = self.challenge.opaque {
            parts.push(format!("opaque=\"{}\"", escape_quoted(opaque)));
        }

        format!("Digest {}", parts.join(", "))
    }
}

pub fn build_basic_header(username: &str, password: &str) -> String {
    let raw = format!("{}:{}", username, password);
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
    format!("Basic {}", encoded)
}

pub fn parse_www_authenticate(header: &str) -> Option<AuthChallenge> {
    let trimmed = header.trim();
    let (scheme, rest) = trimmed.split_once(char::is_whitespace)?;
    let params = parse_auth_params(rest);

    if scheme.eq_ignore_ascii_case("digest") {
        let realm = params.get("realm")?.clone();
        let nonce = params.get("nonce")?.clone();
        let qop = params.get("qop").cloned();
        let opaque = params.get("opaque").cloned();
        let algorithm = match params
            .get("algorithm")
            .map(|s| s.to_ascii_uppercase())
            .as_deref()
        {
            Some("SHA-256") | Some("SHA256") => DigestAlgorithm::Sha256,
            _ => DigestAlgorithm::Md5,
        };
        Some(AuthChallenge::Digest(DigestChallenge {
            realm,
            nonce,
            qop,
            opaque,
            algorithm,
        }))
    } else if scheme.eq_ignore_ascii_case("basic") {
        Some(AuthChallenge::Basic {
            realm: params.get("realm").cloned(),
        })
    } else {
        None
    }
}

fn parse_auth_params(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        while i < len && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        let key_start = i;
        while i < len && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            break;
        }
        let key = input[key_start..i].trim().to_ascii_lowercase();
        i += 1; // skip '='

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let value = if i < len && bytes[i] == b'"' {
            i += 1; // skip opening quote
            let mut val = String::new();
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    val.push(bytes[i + 1] as char);
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    val.push(bytes[i] as char);
                    i += 1;
                }
            }
            val
        } else {
            let val_start = i;
            while i < len && bytes[i] != b',' {
                i += 1;
            }
            input[val_start..i].trim().to_string()
        };

        if !key.is_empty() {
            map.insert(key, value);
        }
    }

    map
}

fn hash_hex(algorithm: DigestAlgorithm, input: &str) -> String {
    match algorithm {
        DigestAlgorithm::Md5 => {
            let digest = md5::compute(input.as_bytes());
            format!("{:x}", digest)
        }
        DigestAlgorithm::Sha256 => {
            let mut hasher = Sha256::new();
            hasher.update(input.as_bytes());
            hex::encode(hasher.finalize())
        }
    }
}

fn generate_cnonce() -> String {
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill(&mut bytes);
    hex::encode(bytes)
}

fn escape_quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dufs_digest_challenge() {
        let header = r#"Digest realm="DUFS",nonce="6b1666baa7d1d4978688599b343b72e816",qop="auth""#;
        let challenge = parse_www_authenticate(header).expect("should parse digest");
        match challenge {
            AuthChallenge::Digest(d) => {
                assert_eq!(d.realm, "DUFS");
                assert_eq!(d.nonce, "6b1666baa7d1d4978688599b343b72e816");
                assert_eq!(d.qop.as_deref(), Some("auth"));
                assert_eq!(d.algorithm, DigestAlgorithm::Md5);

                let mut state = DigestState::new(d);
                let auth_header = state.build_header("alice", "secret", "PROPFIND", "/");
                assert!(auth_header.starts_with("Digest "));
                assert!(auth_header.contains("username=\"alice\""));
                assert!(auth_header.contains("realm=\"DUFS\""));
                assert!(auth_header.contains("qop=auth"));
                assert!(auth_header.contains("nc=00000001"));
            }
            _ => panic!("expected digest challenge"),
        }
    }
}
