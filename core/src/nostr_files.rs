//! Files as Nostr's private messages carry them (kind 15 of NIP-17). A file is encrypted under a key
//! of its own and left on a server where anyone may fetch it; the message holds its address and key.
//! Files are left by Blossom's rules, which ask for a signature by some key: each upload is signed
//! with one made for it and thrown away, so that the server is not told whose file it is.

use std::time::Duration;

use aes_gcm::aead::array::ArraySize;
use aes_gcm::aead::consts::{U12, U16, U32};
use aes_gcm::aead::{Aead, KeyInit, Nonce};
use aes_gcm::aes::Aes256;
use aes_gcm::AesGcm;
use base64::Engine;
use nostr::prelude::{EventBuilder, FinalizeEvent, Keys, Kind, Tag, Timestamp};
use sha2::{Digest, Sha256};

/// Servers that keep a file whose content they cannot tell, from a key they do not know, by a try of
/// nine of them on 2026-12-26. They are tried in this order.
pub const SERVERS: &[&str] = &["https://blossom.ditto.pub", "https://blossom.data.haus"];
/// How long a server may say nothing.
const SILENCE: Duration = Duration::from_secs(30);
/// How long one file may take to come.
const WHOLE: Duration = Duration::from_secs(600);

/// Where a file is and what opens it, as the database keeps it for a file to fetch or one sent.
#[derive(Clone, Debug, PartialEq)]
pub struct Pointer {
    pub url: String,
    /// The key and nonce as the message has them, both "" for a file that is not encrypted.
    pub key: String,
    pub nonce: String,
    /// The hashes of the file as it is kept there and as it was, for one sent from here.
    pub kept: String,
    pub whole: String,
}

impl Pointer {
    pub fn to_bytes(&self) -> Vec<u8> {
        [&self.url, &self.key, &self.nonce, &self.kept, &self.whole].map(|s| s.replace('\n', "")).join("\n").into_bytes()
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut parts = std::str::from_utf8(bytes).ok()?.split('\n').map(str::to_owned);
        Some(Self { url: parts.next()?, key: parts.next()?, nonce: parts.next()?, kept: parts.next()?, whole: parts.next()? })
    }
}

/// Why a file was not fetched.
#[derive(Debug, PartialEq)]
pub enum Missing {
    /// It is larger than was allowed: this large, or at least that.
    Large(i64),
    /// The server says that it is not there, or not for us.
    Refused(String),
    Failed(String),
}

/// What fetches and leaves files. Only encrypted connections are made, which also keeps an address
/// someone sends from reaching into the user's own network, unless `private` allows that.
pub fn client(private: bool) -> reqwest::Client {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    reqwest::Client::builder()
        .https_only(!private)
        .redirect(reqwest::redirect::Policy::limited(3))
        .connect_timeout(Duration::from_secs(10))
        // (some servers refuse a program that does not say what it is; this says nothing of the user)
        .user_agent("Mozilla/5.0")
        .build()
        .unwrap_or_default()
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub async fn fetch(client: &reqwest::Client, url: &str, max: i64) -> Result<Vec<u8>, Missing> {
    let failed = |error: String| Missing::Failed(error);
    let fetching = async {
        let mut response = tokio::time::timeout(SILENCE, client.get(url).send()).await.map_err(|_| failed("no answer".into()))?.map_err(|e| failed(e.to_string()))?;
        let status = response.status();
        if status.is_client_error() {
            return Err(Missing::Refused(status.to_string()));
        }
        if !status.is_success() {
            return Err(failed(status.to_string()));
        }
        if let Some(size) = response.content_length().map(|n| n.min(i64::MAX as u64) as i64).filter(|n| *n > max) {
            return Err(Missing::Large(size));
        }
        let mut bytes = vec![];
        while let Some(chunk) = tokio::time::timeout(SILENCE, response.chunk()).await.map_err(|_| failed("it stopped coming".into()))?.map_err(|e| failed(e.to_string()))? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as i64 > max {
                return Err(Missing::Large(bytes.len() as i64));
            }
        }
        Ok(bytes)
    };
    tokio::time::timeout(WHOLE, fetching).await.unwrap_or_else(|_| Err(failed("it took too long".into())))
}

/// Leaves an encrypted file on the first of these servers that takes it. Returns its address, or
/// what each said, with whether none of them could be reached at all.
pub async fn leave(client: &reqwest::Client, servers: &[String], bytes: &[u8]) -> Result<String, (String, bool)> {
    let now = Timestamp::now().as_secs();
    let tags = [["t", "upload"], ["x", &hash(bytes)], ["size", &bytes.len().to_string()], ["expiration", &(now + 1800).to_string()]].map(|tag| Tag::parse(tag).expect("a tag"));
    let event = EventBuilder::new(Kind::from(24242u16), "Upload").tags(tags).finalize(&Keys::generate()).map_err(|e| (e.to_string(), false))?;
    let signed = format!("Nostr {}", base64::engine::general_purpose::STANDARD.encode(event.as_json()));
    let (mut said, mut offline) = (vec![], true);
    for server in servers {
        // (a minute, and as long as a slow connection takes for the file's size)
        let patience = Duration::from_secs(60 + bytes.len() as u64 / 30_000);
        let sent = client.put(format!("{server}/upload")).header("Content-Type", "application/octet-stream").header("Authorization", &signed).timeout(patience).body(bytes.to_vec()).send().await;
        let error = match sent {
            Ok(response) => {
                offline = false;
                let status = response.status();
                let reason = response.headers().get("X-Reason").and_then(|r| r.to_str().ok()).unwrap_or_default().to_owned();
                let answer: serde_json::Value = response.text().await.ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
                match answer["url"].as_str().filter(|url| status.is_success() && url.starts_with("http")) {
                    Some(url) => return Ok(url.to_owned()),
                    None => format!("{status} {reason}"),
                }
            },
            Err(error) => {
                offline &= error.is_connect();
                error.without_url().to_string()
            },
        };
        said.push(format!("{server}: {}", error.trim()));
    }
    Err((said.join("; "), offline))
}

/// Encrypts a file under a new key. The address in what is returned is still to be filled in.
pub fn encrypt(bytes: &[u8]) -> Result<(Vec<u8>, Pointer), String> {
    let (mut key, mut nonce) = ([0; 32], [0; 16]);
    getrandom::fill(&mut key).and_then(|()| getrandom::fill(&mut nonce)).map_err(|e| e.to_string())?;
    let kept = AesGcm::<Aes256, U16>::new(&key.into()).encrypt(&nonce.into(), bytes).map_err(|e| e.to_string())?;
    let pointer = Pointer { url: String::new(), key: hex::encode(key), nonce: hex::encode(nonce), kept: hash(&kept), whole: hash(bytes) };
    Ok((kept, pointer))
}

pub fn decrypt(pointer: &Pointer, bytes: Vec<u8>) -> Option<Vec<u8>> {
    fn open<N: ArraySize>(key: &[u8; 32], nonce: &[u8], bytes: &[u8]) -> Option<Vec<u8>> {
        AesGcm::<Aes256, N>::new(key.into()).decrypt(&Nonce::<AesGcm<Aes256, N>>::try_from(nonce).ok()?, bytes).ok()
    }
    if pointer.key.is_empty() {
        return Some(bytes);
    }
    let key: [u8; 32] = hex::decode(&pointer.key).ok()?.try_into().ok()?;
    // (some programs send the nonce's own characters in place of its hex digits, as 0xchat allows for)
    [hex::decode(&pointer.nonce).ok(), Some(pointer.nonce.as_bytes().to_vec())].into_iter().flatten().find_map(|nonce| match nonce.len() {
        12 => open::<U12>(&key, &nonce, &bytes),
        16 => open::<U16>(&key, &nonce, &bytes),
        32 => open::<U32>(&key, &nonce, &bytes),
        _ => None,
    })
}

/// What kind of picture these bytes are, of those the window draws and WebP.
pub fn picture_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A file server of its own on this machine: it keeps what is put there under its hash, and gives
    /// it back. Returns its address and what it holds, as (path, bytes).
    pub async fn server() -> (String, Arc<Mutex<Vec<(String, Vec<u8>)>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let held: Arc<Mutex<Vec<(String, Vec<u8>)>>> = Default::default();
        let (address, files) = (url.clone(), held.clone());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (address, files) = (address.clone(), files.clone());
                tokio::spawn(async move {
                    let mut got = vec![];
                    let head = loop {
                        let mut buffer = [0; 65536];
                        let n = stream.read(&mut buffer).await.unwrap_or(0);
                        got.extend_from_slice(&buffer[..n]);
                        match got.windows(4).position(|w| w == b"\r\n\r\n") {
                            Some(at) => break at + 4,
                            None if n == 0 => return,
                            None => {},
                        }
                    };
                    let asked = String::from_utf8_lossy(&got[..head]).to_ascii_lowercase();
                    let path = asked.split(' ').nth(1).unwrap_or("/").to_owned();
                    let (status, body) = if asked.starts_with("put") {
                        let length: usize = asked.lines().find_map(|l| l.strip_prefix("content-length: ")).unwrap().trim().parse().unwrap();
                        assert!(asked.contains("authorization: nostr "), "{asked}");
                        while got.len() < head + length {
                            let mut buffer = [0; 65536];
                            let n = stream.read(&mut buffer).await.unwrap();
                            got.extend_from_slice(&buffer[..n]);
                        }
                        let bytes = got[head..].to_vec();
                        let path = format!("/{}", hash(&bytes));
                        files.lock().unwrap().push((path.clone(), bytes));
                        ("200 OK", format!("{{\"url\":\"{address}{path}\"}}").into_bytes())
                    } else {
                        match files.lock().unwrap().iter().find(|f| f.0 == path) {
                            Some(file) => ("200 OK", file.1.clone()),
                            None => ("404 Not Found", vec![]),
                        }
                    };
                    let _ = stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        (url, held)
    }

    #[tokio::test]
    async fn a_file_is_left_encrypted_and_comes_back_whole() {
        let (url, held) = server().await;
        let file: Vec<u8> = (0..200_000u32).flat_map(|i| i.to_le_bytes()).collect();
        let (kept, mut pointer) = encrypt(&file).unwrap();
        let client = client(true);
        // (the first server is not there, so the second is used)
        pointer.url = leave(&client, &["http://127.0.0.1:1".into(), url.clone()], &kept).await.unwrap();
        assert_ne!(held.lock().unwrap()[0].1, file);
        let pointer = Pointer::from_bytes(&pointer.to_bytes()).unwrap();
        let fetched = fetch(&client, &pointer.url, 10 << 20).await.unwrap();
        assert_eq!(hash(&fetched), pointer.kept);
        assert_eq!(decrypt(&pointer, fetched.clone()).as_deref(), Some(&file[..]));
        // One changed on the way is not taken for the file.
        let mut changed = fetched;
        changed[9] ^= 1;
        assert_eq!(decrypt(&pointer, changed), None);
        assert_eq!(fetch(&client, &pointer.url, 1000).await, Err(Missing::Large(kept.len() as i64)));
        assert!(matches!(fetch(&client, &format!("{url}/nothing"), 1000).await, Err(Missing::Refused(_))));
        // What strangers send is fetched over an encrypted connection or not at all.
        assert!(matches!(fetch(&super::client(false), &pointer.url, 10 << 20).await, Err(Missing::Failed(_))));
        assert!(leave(&client, &["http://127.0.0.1:1".into()], &kept).await.unwrap_err().1, "said to be offline");
    }

    #[test]
    fn files_of_other_programs_open() {
        // AES-256-GCM's test case 14 (a key and a nonce of zeros), whose nonce has 12 bytes.
        let pointer = Pointer { url: String::new(), key: "00".repeat(32), nonce: "00".repeat(12), kept: String::new(), whole: String::new() };
        let kept = hex::decode("cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919").unwrap();
        assert_eq!(decrypt(&pointer, kept), Some(vec![0; 16]));
        // One whose nonce is given as its own characters.
        let nonce = "abcdefghijklmnop";
        let kept = AesGcm::<Aes256, U16>::new(&[7; 32].into()).encrypt(&Nonce::<AesGcm<Aes256, U16>>::try_from(nonce.as_bytes()).unwrap(), &b"hello"[..]).unwrap();
        assert_eq!(decrypt(&Pointer { key: "07".repeat(32), nonce: nonce.into(), ..pointer.clone() }, kept), Some(b"hello".to_vec()));
        assert_eq!(decrypt(&Pointer { key: String::new(), ..pointer }, b"plain".to_vec()), Some(b"plain".to_vec()));
    }
}
