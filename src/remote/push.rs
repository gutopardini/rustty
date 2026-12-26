//! Pure-Rust Web Push (RFC 8291 `aes128gcm` + RFC 8292 VAPID ES256) sender and store.
//!
//! Compatible with iOS Safari 16.4+ APNs Web Push, Chrome/Android FCM, and Firefox,
//! with zero external relay servers and zero C/OpenSSL dependencies.

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hkdf::Hkdf;
use p256::ecdh::EphemeralSecret;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::rand_core::{OsRng, RngCore};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding};
use p256::PublicKey;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

const RECORD_SIZE: u32 = 4096;
const VAPID_SUBJECT: &str = "mailto:rustty@localhost";
const VAPID_TTL_SECS: u64 = 12 * 60 * 60;
const PUSH_TTL_HEADER: &str = "300";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub created_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredVapid {
    pkcs8_pem: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PushPayload<'a> {
    pub tab_id: u64,
    pub title: &'a str,
    pub body: &'a str,
    pub url: String,
}

struct PushJob {
    tab_id: u64,
    title: String,
    body: String,
}

pub struct PushService {
    dir: PathBuf,
    signing_key: SigningKey,
    public_key_b64: String,
    subs: Arc<Mutex<Vec<PushSubscription>>>,
    tx: Option<mpsc::Sender<PushJob>>,
}

impl PushService {
    pub fn open(dir: PathBuf, on_change: impl Fn() + Send + Sync + 'static) -> Self {
        let _ = create_private_dir(&dir);
        let signing_key = load_or_create_vapid(&dir);
        let pub_bytes = signing_key.verifying_key().to_encoded_point(false);
        let public_key_b64 = URL_SAFE_NO_PAD.encode(pub_bytes.as_bytes());
        let subs = Arc::new(Mutex::new(load_subscriptions(&dir)));

        let worker_dir = dir.clone();
        let worker_key = signing_key.clone();
        let worker_pub = public_key_b64.clone();
        let worker_subs = Arc::clone(&subs);
        let (tx, rx) = mpsc::channel::<PushJob>();
        let spawn = std::thread::Builder::new()
            .name("rustty-push".into())
            .spawn(move || {
                let agent = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(10)))
                    .http_status_as_error(false)
                    .build()
                    .new_agent();
                while let Ok(job) = rx.recv() {
                    let snapshot = worker_subs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if snapshot.is_empty() {
                        continue;
                    }
                    let url = if job.tab_id > 0 {
                        format!("/?tab={}", job.tab_id)
                    } else {
                        "/".to_string()
                    };
                    let Ok(payload_json) = serde_json::to_vec(&PushPayload {
                        tab_id: job.tab_id,
                        title: &job.title,
                        body: &job.body,
                        url,
                    }) else {
                        continue;
                    };
                    let mut expired = Vec::new();
                    for sub in snapshot {
                        match send_one(&agent, &worker_key, &worker_pub, &sub, &payload_json) {
                            Ok(status) if status == 404 || status == 410 => {
                                tracing::debug!(endpoint = %sub.endpoint, status, "pruning expired push subscription");
                                expired.push(sub.endpoint);
                            }
                            Ok(status) if status >= 400 => {
                                tracing::debug!(endpoint = %sub.endpoint, status, "web push rejected");
                            }
                            Ok(_) => {}
                            Err(err) => {
                                tracing::debug!(endpoint = %sub.endpoint, %err, "web push delivery failed");
                            }
                        }
                    }
                    if !expired.is_empty() {
                        let mut guard = worker_subs.lock().unwrap_or_else(|e| e.into_inner());
                        let before = guard.len();
                        guard.retain(|sub| !expired.contains(&sub.endpoint));
                        if guard.len() != before {
                            let _ = save_subscriptions(&worker_dir, &guard);
                            drop(guard);
                            on_change();
                        }
                    }
                }
            });

        Self {
            dir,
            signing_key,
            public_key_b64,
            subs,
            tx: spawn.ok().map(|_| tx),
        }
    }

    /// Creates an in-memory push service without spawning a network thread (for unit tests).
    #[cfg(test)]
    pub fn for_test(dir: PathBuf) -> Self {
        let _ = create_private_dir(&dir);
        let signing_key = SigningKey::random(&mut OsRng);
        let pub_bytes = signing_key.verifying_key().to_encoded_point(false);
        let public_key_b64 = URL_SAFE_NO_PAD.encode(pub_bytes.as_bytes());
        Self {
            dir,
            signing_key,
            public_key_b64,
            subs: Arc::new(Mutex::new(Vec::new())),
            tx: None,
        }
    }

    pub fn public_key(&self) -> &str {
        &self.public_key_b64
    }

    pub fn subscriber_count(&self) -> usize {
        self.subs.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn subscribe(&self, mut sub: PushSubscription) -> Result<usize, String> {
        let endpoint = sub.endpoint.trim();
        if !endpoint.starts_with("https://") {
            return Err("push endpoint must use https://".to_string());
        }
        decode_key(&sub.p256dh, 65).map_err(|_| "invalid p256dh key".to_string())?;
        decode_key(&sub.auth, 16).map_err(|_| "invalid auth secret".to_string())?;
        sub.endpoint = endpoint.to_string();
        if sub.created_at == 0 {
            sub.created_at = now_unix();
        }
        let mut guard = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.iter_mut().find(|item| item.endpoint == sub.endpoint) {
            *existing = sub;
        } else {
            guard.push(sub);
        }
        let count = guard.len();
        save_subscriptions(&self.dir, &guard).map_err(|err| err.to_string())?;
        Ok(count)
    }

    pub fn unsubscribe(&self, endpoint: &str) -> Result<usize, String> {
        let mut guard = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|item| item.endpoint != endpoint);
        let count = guard.len();
        save_subscriptions(&self.dir, &guard).map_err(|err| err.to_string())?;
        Ok(count)
    }

    pub fn notify(&self, tab_id: u64, title: String, body: String) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(PushJob { tab_id, title, body });
        }
    }

    pub fn signing_key(&self) -> &SigningKey {
        &self.signing_key
    }
}

fn send_one(
    agent: &ureq::Agent,
    signing_key: &SigningKey,
    public_key_b64: &str,
    sub: &PushSubscription,
    payload: &[u8],
) -> Result<u16, String> {
    let audience = endpoint_origin(&sub.endpoint)?;
    let jwt = build_vapid_jwt(signing_key, &audience, now_unix() + VAPID_TTL_SECS)?;
    let auth_header = format!("vapid t={jwt}, k={public_key_b64}");

    let ua_pub = decode_key(&sub.p256dh, 65)?;
    let auth_secret = decode_key(&sub.auth, 16)?;
    let encrypted = encrypt_aes128gcm(payload, &ua_pub, &auth_secret)?;

    let response = agent
        .post(&sub.endpoint)
        .header("Authorization", &auth_header)
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header("TTL", PUSH_TTL_HEADER)
        .header("Urgency", "high")
        .send(&encrypted[..])
        .map_err(|err| err.to_string())?;

    Ok(response.status().as_u16())
}

/// Extracts `scheme://host[:port]` origin from a push service endpoint URL.
pub fn endpoint_origin(endpoint: &str) -> Result<String, String> {
    let (scheme, rest) = endpoint
        .split_once("://")
        .ok_or_else(|| "invalid endpoint url".to_string())?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("missing endpoint host".to_string());
    }
    Ok(format!("{scheme}://{authority}"))
}

/// Builds an RFC 8292 ES256 VAPID JWT (`header.claims.sig`).
pub fn build_vapid_jwt(
    signing_key: &SigningKey,
    audience: &str,
    exp_unix: u64,
) -> Result<String, String> {
    let header_json = r#"{"typ":"JWT","alg":"ES256"}"#;
    let claims = serde_json::json!({
        "aud": audience,
        "exp": exp_unix,
        "sub": VAPID_SUBJECT,
    });
    let claims_json = serde_json::to_vec(&claims).map_err(|err| err.to_string())?;
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(claims_json)
    );
    let sig: Signature = signing_key.sign(signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
    Ok(format!("{signing_input}.{sig_b64}"))
}

/// Encrypts a Web Push payload using RFC 8291 (`aes128gcm` content encoding).
pub fn encrypt_aes128gcm(
    plaintext: &[u8],
    ua_public_bytes: &[u8],
    auth_secret: &[u8],
) -> Result<Vec<u8>, String> {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let ephemeral = EphemeralSecret::random(&mut OsRng);
    encrypt_aes128gcm_with_params(plaintext, ua_public_bytes, auth_secret, &ephemeral, &salt)
}

fn encrypt_aes128gcm_with_params(
    plaintext: &[u8],
    ua_public_bytes: &[u8],
    auth_secret: &[u8],
    as_secret: &EphemeralSecret,
    salt: &[u8; 16],
) -> Result<Vec<u8>, String> {
    let ua_public = PublicKey::from_sec1_bytes(ua_public_bytes)
        .map_err(|err| format!("invalid ua public key: {err}"))?;
    let as_public_point = as_secret.public_key().to_encoded_point(false);
    let as_public_bytes = as_public_point.as_bytes();
    if as_public_bytes.len() != 65 || ua_public_bytes.len() != 65 {
        return Err("expected uncompressed 65-byte P-256 keys".to_string());
    }
    let ecdh = as_secret.diffie_hellman(&ua_public);
    let (cek, nonce_bytes) =
        derive_content_keys(ecdh.raw_secret_bytes(), auth_secret, ua_public_bytes, as_public_bytes, salt)?;

    // Single final record delimiter (0x02) per RFC 8188 section 2.
    let mut padded = Vec::with_capacity(plaintext.len() + 1);
    padded.extend_from_slice(plaintext);
    padded.push(0x02);

    let cipher = Aes128Gcm::new_from_slice(&cek).map_err(|err| err.to_string())?;
    let nonce = Nonce::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(&nonce, padded.as_ref())
        .map_err(|err| format!("aes128gcm encrypt failed: {err}"))?;

    let mut body = Vec::with_capacity(16 + 4 + 1 + 65 + ciphertext.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(65u8);
    body.extend_from_slice(as_public_bytes);
    body.extend_from_slice(&ciphertext);
    Ok(body)
}

fn derive_content_keys(
    ecdh_secret: &[u8],
    auth_secret: &[u8],
    ua_public_bytes: &[u8],
    as_public_bytes: &[u8],
    salt: &[u8; 16],
) -> Result<([u8; 16], [u8; 12]), String> {
    let prk_key = Hkdf::<Sha256>::new(Some(auth_secret), ecdh_secret);
    let mut key_info = Vec::with_capacity(14 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info\0");
    key_info.extend_from_slice(ua_public_bytes);
    key_info.extend_from_slice(as_public_bytes);
    let mut ikm = [0u8; 32];
    prk_key
        .expand(&key_info, &mut ikm)
        .map_err(|err| err.to_string())?;

    let prk = Hkdf::<Sha256>::new(Some(salt), &ikm);
    let mut cek = [0u8; 16];
    prk.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .map_err(|err| err.to_string())?;
    let mut nonce = [0u8; 12];
    prk.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .map_err(|err| err.to_string())?;
    Ok((cek, nonce))
}

fn decode_key(b64: &str, expected_len: usize) -> Result<Vec<u8>, String> {
    let clean = b64.trim().trim_end_matches('=');
    let bytes = URL_SAFE_NO_PAD
        .decode(clean)
        .map_err(|err| err.to_string())?;
    if bytes.len() != expected_len {
        return Err(format!("expected {expected_len} bytes, got {}", bytes.len()));
    }
    Ok(bytes)
}

fn load_or_create_vapid(dir: &Path) -> SigningKey {
    let path = dir.join("vapid.json");
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(stored) = serde_json::from_str::<StoredVapid>(&text)
        && let Ok(key) = SigningKey::from_pkcs8_pem(&stored.pkcs8_pem)
    {
        return key;
    }
    let key = SigningKey::random(&mut OsRng);
    if let Ok(pem) = key.to_pkcs8_pem(LineEnding::LF) {
        let stored = StoredVapid {
            pkcs8_pem: pem.to_string(),
        };
        if let Ok(json) = serde_json::to_vec_pretty(&stored) {
            let _ = write_private_atomic(&path, &json);
        }
    }
    key
}

fn load_subscriptions(dir: &Path) -> Vec<PushSubscription> {
    let path = dir.join("push-subs.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_subscriptions(dir: &Path, subs: &[PushSubscription]) -> std::io::Result<()> {
    create_private_dir(dir)?;
    let json = serde_json::to_vec_pretty(subs).map_err(std::io::Error::other)?;
    write_private_atomic(&dir.join("push-subs.json"), &json)
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    Ok(())
}

pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Verifier;

    #[test]
    fn rfc8291_aes128gcm_encrypt_decrypt_roundtrip() {
        let ua_secret = EphemeralSecret::random(&mut OsRng);
        let ua_public = ua_secret.public_key().to_encoded_point(false);
        let as_secret = EphemeralSecret::random(&mut OsRng);
        let mut auth = [0u8; 16];
        let mut salt = [0u8; 16];
        OsRng.fill_bytes(&mut auth);
        OsRng.fill_bytes(&mut salt);

        let plaintext = br#"{"tab_id":2,"title":"Claude","body":"Done"}"#;
        let wire = encrypt_aes128gcm_with_params(
            plaintext,
            ua_public.as_bytes(),
            &auth,
            &as_secret,
            &salt,
        )
        .expect("encrypt");

        // Header: salt(16) || rs(4) || idlen(1) || as_pub(65)
        assert_eq!(&wire[..16], &salt);
        assert_eq!(u32::from_be_bytes(wire[16..20].try_into().unwrap()), RECORD_SIZE);
        assert_eq!(wire[20], 65);
        let as_pub_bytes = &wire[21..86];
        let ciphertext = &wire[86..];

        let as_pub = PublicKey::from_sec1_bytes(as_pub_bytes).unwrap();
        let ecdh = ua_secret.diffie_hellman(&as_pub);
        let (cek, nonce_bytes) = derive_content_keys(
            ecdh.raw_secret_bytes(),
            &auth,
            ua_public.as_bytes(),
            as_pub_bytes,
            &salt,
        )
        .unwrap();
        let cipher = Aes128Gcm::new_from_slice(&cek).unwrap();
        let decrypted = cipher
            .decrypt(&Nonce::from(nonce_bytes), ciphertext)
            .expect("decrypt");
        assert_eq!(decrypted.last().copied(), Some(0x02));
        assert_eq!(&decrypted[..decrypted.len() - 1], plaintext);
    }

    #[test]
    fn vapid_jwt_has_valid_es256_signature_and_claims() {
        let key = SigningKey::random(&mut OsRng);
        let jwt = build_vapid_jwt(&key, "https://web.push.apple.com", 1_900_000_000).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);

        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["typ"], "JWT");

        let claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://web.push.apple.com");
        assert_eq!(claims["exp"], 1_900_000_000);

        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        let signed = format!("{}.{}", parts[0], parts[1]);
        key.verifying_key().verify(signed.as_bytes(), &sig).expect("valid signature");
    }

    #[test]
    fn subscription_store_dedupes_and_persists() {
        let dir = std::env::temp_dir().join(format!("rustty-push-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let svc = PushService::for_test(dir.clone());
        let ua_key = EphemeralSecret::random(&mut OsRng);
        let p256dh = URL_SAFE_NO_PAD.encode(ua_key.public_key().to_encoded_point(false).as_bytes());
        let auth = URL_SAFE_NO_PAD.encode([7u8; 16]);

        let sub = PushSubscription {
            endpoint: "https://fcm.googleapis.com/fcm/send/abc".to_string(),
            p256dh: p256dh.clone(),
            auth: auth.clone(),
            label: "Pixel".to_string(),
            created_at: 0,
        };
        assert_eq!(svc.subscribe(sub.clone()).unwrap(), 1);
        assert_eq!(svc.subscribe(sub).unwrap(), 1);
        assert_eq!(load_subscriptions(&dir).len(), 1);
        assert_eq!(svc.unsubscribe("https://fcm.googleapis.com/fcm/send/abc").unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn endpoint_origin_parses_standard_push_hosts() {
        assert_eq!(
            endpoint_origin("https://web.push.apple.com/QHF123?foo=1").unwrap(),
            "https://web.push.apple.com"
        );
        assert_eq!(
            endpoint_origin("https://fcm.googleapis.com:443/fcm/send/xyz").unwrap(),
            "https://fcm.googleapis.com:443"
        );
    }
}
