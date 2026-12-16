//! Checks the identity token a scheduler sends with the alert check.
//!
//! A bearer token kept in a scheduler job's headers is readable by everyone
//! who may look at the job. Cloud Scheduler can instead sign each request as
//! a service account: Google issues a short-lived identity token, a JWT
//! signed with Google's keys that names the account and the audience the job
//! was set up with, so the job holds nothing secret.
//!
//! The service is public, so Cloud Run doesn't check that token; the server
//! does. A token is accepted when Google signed it, it hasn't expired, and it
//! is for this server's audience and from the one service account the server
//! was told about. Google's public keys are fetched from a fixed address and
//! kept until they are due again.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;

/// Where Google publishes the keys its identity tokens are signed with.
const GOOGLE_CERTS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";

/// Who issues them. Google documents both spellings.
const ISSUERS: [&str; 2] = ["https://accounts.google.com", "accounts.google.com"];

/// Google's identity tokens are about 1 KB.
const MAX_TOKEN: usize = 8 * 1024;

/// Google's key list is about 2 KB.
const MAX_CERTS: usize = 64 * 1024;

/// How far the scheduler's clock and this one may disagree.
const LEEWAY_S: u64 = 60;

/// The key list is asked for at most this often, however many tokens name a
/// key that isn't in it.
const REFETCH_GAP: Duration = Duration::from_secs(60);

/// How long a key list is kept when its answer doesn't say.
const DEFAULT_FRESH: Duration = Duration::from_secs(3600);

/// A key list that can't be renewed is used this long past its fetch, then
/// no token is accepted: a key Google has withdrawn must not count for good.
const MAX_STALE: Duration = Duration::from_secs(24 * 3600);

/// Why a token wasn't accepted.
#[derive(Debug, PartialEq)]
pub enum Refusal {
    /// The token isn't one this server takes. The reason is for the log.
    Wrong(String),
    /// Google's keys couldn't be had, so nothing can be said about the token.
    Unavailable(String),
}

pub struct Verifier {
    email: String,
    audience: String,
    certs_url: String,
    client: reqwest::Client,
    keys: Mutex<Keys>,
    refetch_gap: Duration,
    max_stale: Duration,
}

#[derive(Default)]
struct Keys {
    by_kid: HashMap<String, Key>,
    /// When the list in `by_kid` was fetched.
    fetched: Option<Instant>,
    fresh_for: Duration,
    /// When the list was last asked for, whether or not it came.
    tried: Option<Instant>,
    last_error: Option<String>,
}

#[derive(Clone)]
struct Key {
    n: Vec<u8>,
    e: Vec<u8>,
}

#[derive(Deserialize)]
struct Header {
    #[serde(default)]
    alg: String,
    #[serde(default)]
    kid: String,
}

#[derive(Deserialize)]
struct Jwks {
    #[serde(default)]
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    #[serde(default)]
    kty: String,
    #[serde(default)]
    kid: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    #[serde(default)]
    n: String,
    #[serde(default)]
    e: String,
}

/// Whether a bearer value has the shape of a signed token, as opposed to the
/// admin or check token: worth a look at its signature.
pub fn looks_like_token(given: &str) -> bool {
    given.starts_with("eyJ") && given.matches('.').count() == 2
}

/// A value from a token, short enough for a log line.
fn short(v: &str) -> String {
    v.chars().take(120).collect()
}

impl Verifier {
    /// Accepts tokens Google issued for `audience` to the service account
    /// `email`.
    pub fn google(email: &str, audience: &str) -> Result<Self, String> {
        let email = email.trim().to_ascii_lowercase();
        let audience = audience.trim().to_string();
        // Only service accounts: a person's Google account must never be one
        // a typo away from running the checks.
        let (name, domain) = email.split_once('@').unwrap_or_default();
        if name.is_empty()
            || !domain.ends_with(".gserviceaccount.com")
            || email.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(
                "CHECK_SERVICE_ACCOUNT must be a service account's address (…gserviceaccount.com)"
                    .into(),
            );
        }
        if audience.is_empty()
            || audience.len() > 512
            || audience
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("CHECK_AUDIENCE must be 1 to 512 characters without spaces".into());
        }
        Ok(Self::new(email, audience, GOOGLE_CERTS_URL.to_string()))
    }

    fn new(email: String, audience: String, certs_url: String) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .expect("http client");
        Verifier {
            email,
            audience,
            certs_url,
            client,
            keys: Mutex::new(Keys::default()),
            refetch_gap: REFETCH_GAP,
            max_stale: MAX_STALE,
        }
    }

    /// Whose tokens are accepted, for the startup log line.
    pub fn describe(&self) -> String {
        format!(
            "Google identity tokens of {} for audience {}",
            self.email, self.audience
        )
    }

    /// Ok when `token` is Google's word that the request comes from the
    /// service account, for this server, now.
    pub async fn verify(&self, token: &str) -> Result<(), Refusal> {
        let wrong = |why: &str| Refusal::Wrong(why.to_string());
        if token.len() > MAX_TOKEN {
            return Err(wrong("it is too long to be an identity token"));
        }
        let mut parts = token.split('.');
        let (Some(head), Some(body), Some(sig), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(wrong("it isn't a signed token"));
        };
        let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).ok();
        let header: Header = decode(head)
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| wrong("its header can't be read"))?;
        // One way of signing and no other: a token that picks its own
        // (`none`, or a shared-key one made with the public key) is refused
        // before any key is looked at.
        if header.alg != "RS256" {
            return Err(Refusal::Wrong(format!(
                "it is signed with {:?}, not RS256",
                short(&header.alg)
            )));
        }
        if header.kid.is_empty() || header.kid.len() > 128 {
            return Err(wrong("it doesn't name the key it was signed with"));
        }
        let sig = decode(sig).ok_or_else(|| wrong("its signature can't be read"))?;
        let key = self.key(&header.kid).await?;
        let signed = &token.as_bytes()[..head.len() + 1 + body.len()];
        RsaPublicKeyComponents {
            n: &key.n,
            e: &key.e,
        }
        .verify(&RSA_PKCS1_2048_8192_SHA256, signed, &sig)
        .map_err(|_| wrong("its signature isn't Google's"))?;
        // Only what Google signed is read.
        let claims: Value = decode(body)
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| wrong("its claims can't be read"))?;
        self.check_claims(&claims, unix_now())
            .map_err(Refusal::Wrong)
    }

    /// What a token Google signed must say to count here.
    fn check_claims(&self, claims: &Value, now: u64) -> Result<(), String> {
        let text = |name: &str| claims[name].as_str().unwrap_or("");
        if !ISSUERS.contains(&text("iss")) {
            return Err(format!("it was issued by {:?}", short(text("iss"))));
        }
        // One audience, as a string: a list would also be for someone else.
        if text("aud") != self.audience {
            let aud = match &claims["aud"] {
                Value::String(s) => short(s),
                other => short(&other.to_string()),
            };
            return Err(format!(
                "it is for audience {aud:?}, not {:?}",
                self.audience
            ));
        }
        if !text("email").eq_ignore_ascii_case(&self.email) {
            return Err(format!(
                "it is from {:?}, not {:?}",
                short(text("email")),
                self.email
            ));
        }
        if claims["email_verified"] != Value::Bool(true) {
            return Err("its account's address isn't verified".into());
        }
        let Some(exp) = claims["exp"].as_u64() else {
            return Err("it doesn't say when it expires".into());
        };
        if now >= exp.saturating_add(LEEWAY_S) {
            return Err(format!("it expired {} s ago", now - exp));
        }
        for name in ["iat", "nbf"] {
            if let Some(from) = claims[name].as_u64()
                && now.saturating_add(LEEWAY_S) < from
            {
                return Err(format!("it isn't valid for another {} s", from - now));
            }
        }
        Ok(())
    }

    /// The key Google lists under `kid`. The list is fetched when it is due
    /// or doesn't have the key (Google replaces its keys every few days),
    /// but not more often than once a minute.
    async fn key(&self, kid: &str) -> Result<Key, Refusal> {
        let mut keys = self.keys.lock().await;
        let now = Instant::now();
        let fresh = keys.fetched.is_some_and(|at| now < at + keys.fresh_for);
        let due = !fresh || !keys.by_kid.contains_key(kid);
        if due && keys.tried.is_none_or(|at| now >= at + self.refetch_gap) {
            keys.tried = Some(now);
            match self.fetch().await {
                Ok((by_kid, fresh_for)) => {
                    keys.by_kid = by_kid;
                    keys.fetched = Some(now);
                    keys.fresh_for = fresh_for;
                    keys.last_error = None;
                }
                Err(e) => {
                    tracing::warn!("alert check: Google's signing keys: {e}");
                    keys.last_error = Some(e);
                }
            }
        }
        if !keys.fetched.is_some_and(|at| now < at + self.max_stale) {
            keys.by_kid.clear();
            let why = keys.last_error.as_deref().unwrap_or("not fetched yet");
            return Err(Refusal::Unavailable(format!(
                "Google's signing keys are not available: {why}"
            )));
        }
        keys.by_kid
            .get(kid)
            .cloned()
            .ok_or_else(|| Refusal::Wrong("it is signed with a key Google doesn't list".into()))
    }

    async fn fetch(&self) -> Result<(HashMap<String, Key>, Duration), String> {
        let mut res = self
            .client
            .get(&self.certs_url)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("the key list answered {}", res.status()));
        }
        let fresh_for = res
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .and_then(max_age)
            .unwrap_or(DEFAULT_FRESH)
            .clamp(Duration::from_secs(300), MAX_STALE);
        let mut body = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
            if body.len() + chunk.len() > MAX_CERTS {
                return Err("the key list is too large".into());
            }
            body.extend_from_slice(&chunk);
        }
        let list: Jwks = serde_json::from_slice(&body).map_err(|e| format!("odd key list: {e}"))?;
        let mut by_kid = HashMap::new();
        for k in list.keys {
            let signs = k.usage.as_deref().is_none_or(|u| u == "sig")
                && k.alg.as_deref().is_none_or(|a| a == "RS256");
            if k.kty != "RSA" || !signs || k.kid.is_empty() {
                continue;
            }
            let part = |v: &str| URL_SAFE_NO_PAD.decode(v.trim_end_matches('=')).ok();
            if let (Some(n), Some(e)) = (part(&k.n), part(&k.e)) {
                by_kid.insert(k.kid, Key { n, e });
            }
        }
        if by_kid.is_empty() {
            return Err("the key list has no RSA signing keys".into());
        }
        Ok((by_kid, fresh_for))
    }
}

/// The `max-age` of a `Cache-Control` value.
fn max_age(cache_control: &str) -> Option<Duration> {
    cache_control
        .split(',')
        .filter_map(|d| d.trim().strip_prefix("max-age="))
        .find_map(|v| v.trim().parse().ok())
        .map(Duration::from_secs)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A stand-in for Google in tests: a key list served on this machine, and
/// tokens signed with keys made for the tests.
#[cfg(test)]
pub mod testing {
    use super::*;
    use ring::signature::RsaKeyPair;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

    // Keys made for tests only (`openssl genpkey -algorithm RSA`); they
    // belong to no account.
    pub const KEY: &str = include_str!("testdata/test_service_account_key.pem");
    pub const OTHER_KEY: &str = include_str!("testdata/test_other_key.pem");

    pub const EMAIL: &str = "tagging-server-scheduler@example-project.iam.gserviceaccount.com";
    pub const AUDIENCE: &str = "https://tagging-server-abc123-ey.a.run.app";

    pub fn pair(pem: &str) -> RsaKeyPair {
        RsaKeyPair::from_pkcs8(&crate::google::pem_der(pem).unwrap()).unwrap()
    }

    pub fn now() -> u64 {
        unix_now()
    }

    /// The claims of a token Google would issue to the scheduler right now.
    pub fn claims() -> Value {
        serde_json::json!({
            "iss": "https://accounts.google.com",
            "aud": AUDIENCE,
            "azp": "112233445566778899000",
            "email": EMAIL,
            "email_verified": true,
            "sub": "112233445566778899000",
            "iat": now(),
            "exp": now() + 3600,
        })
    }

    fn b64(bytes: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    /// `claims` signed with `pem` under the key name `kid`.
    pub fn sign(pem: &str, kid: &str, claims: &Value) -> String {
        let head = serde_json::json!({ "alg": "RS256", "kid": kid, "typ": "JWT" });
        let signed = format!(
            "{}.{}",
            b64(head.to_string().as_bytes()),
            b64(claims.to_string().as_bytes())
        );
        let key = pair(pem);
        let mut sig = vec![0; key.public().modulus_len()];
        key.sign(
            &ring::signature::RSA_PKCS1_SHA256,
            &ring::rand::SystemRandom::new(),
            signed.as_bytes(),
            &mut sig,
        )
        .unwrap();
        format!("{signed}.{}", b64(&sig))
    }

    /// The public half of `pem` as an entry of a key list.
    pub fn jwk(pem: &str, kid: &str) -> Value {
        let public: RsaPublicKeyComponents<Vec<u8>> = pair(pem).public().into();
        serde_json::json!({
            "kty": "RSA", "alg": "RS256", "use": "sig", "kid": kid,
            "n": b64(&public.n), "e": b64(&public.e),
        })
    }

    pub struct Issuer {
        pub url: String,
        pub fetches: Arc<AtomicUsize>,
        pub up: Arc<AtomicBool>,
        pub list: Arc<std::sync::Mutex<Value>>,
    }

    impl Issuer {
        /// Serves a key list with `KEY` as `key-1`.
        pub async fn start() -> Self {
            let fetches = Arc::new(AtomicUsize::new(0));
            let up = Arc::new(AtomicBool::new(true));
            let list = Arc::new(std::sync::Mutex::new(
                serde_json::json!({ "keys": [jwk(KEY, "key-1")] }),
            ));
            let (f, u, l) = (fetches.clone(), up.clone(), list.clone());
            let app = axum::Router::new().route(
                "/certs",
                axum::routing::get(move || {
                    let (f, u, l) = (f.clone(), u.clone(), l.clone());
                    async move {
                        f.fetch_add(1, Relaxed);
                        if !u.load(Relaxed) {
                            return (axum::http::StatusCode::SERVICE_UNAVAILABLE, String::new());
                        }
                        (axum::http::StatusCode::OK, l.lock().unwrap().to_string())
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/certs", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            Issuer {
                url,
                fetches,
                up,
                list,
            }
        }

        /// A verifier that takes this issuer for Google.
        pub fn verifier(&self) -> Verifier {
            Verifier::new(EMAIL.into(), AUDIENCE.into(), self.url.clone())
        }

        /// A token as the scheduler would carry it.
        pub fn token(&self) -> String {
            sign(KEY, "key-1", &claims())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    fn wrong(r: Result<(), Refusal>) -> String {
        match r {
            Err(Refusal::Wrong(why)) => why,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn googles_word_for_the_scheduler_is_taken_and_nothing_else_is() {
        let google = Issuer::start().await;
        let v = google.verifier();
        assert_eq!(v.verify(&google.token()).await, Ok(()));

        // Signed by Google, but not what this server was told to expect.
        let with = |name: &str, value: Value| {
            let mut c = claims();
            c[name] = value;
            sign(KEY, "key-1", &c)
        };
        let json = |v: serde_json::Value| v;
        for (name, value, says) in [
            (
                "aud",
                json("https://another-service.run.app".into()),
                "audience",
            ),
            (
                "aud",
                serde_json::json!([AUDIENCE, "https://another"]),
                "audience",
            ),
            ("aud", Value::Null, "audience"),
            ("email", json("someone@gmail.com".into()), "it is from"),
            (
                "email",
                json("other@example-project.iam.gserviceaccount.com".into()),
                "it is from",
            ),
            ("email", Value::Null, "it is from"),
            ("email_verified", json(false.into()), "isn't verified"),
            ("email_verified", json("true".into()), "isn't verified"),
            (
                "iss",
                json("https://accounts.example.com".into()),
                "issued by",
            ),
            ("iss", json(EMAIL.into()), "issued by"),
            ("exp", json((now() - 120).into()), "expired"),
            ("exp", Value::Null, "doesn't say when it expires"),
            ("iat", json((now() + 600).into()), "isn't valid for another"),
            ("nbf", json((now() + 600).into()), "isn't valid for another"),
        ] {
            let why = wrong(v.verify(&with(name, value.clone())).await);
            assert!(why.contains(says), "{name}={value}: {why}");
        }
        // Clocks a few seconds apart are not a reason to refuse.
        assert_eq!(v.verify(&with("exp", (now() - 5).into())).await, Ok(()));
        assert_eq!(v.verify(&with("iat", (now() + 5).into())).await, Ok(()));
        // The other spelling of the issuer, and the address in other case.
        assert_eq!(
            v.verify(&with("iss", "accounts.google.com".into())).await,
            Ok(())
        );
        assert_eq!(
            v.verify(&with("email", EMAIL.to_uppercase().into())).await,
            Ok(())
        );
        // One fetch of the key list served all of these.
        assert_eq!(google.fetches.load(Relaxed), 1);
    }

    #[tokio::test]
    async fn a_token_google_did_not_sign_is_refused() {
        let google = Issuer::start().await;
        let v = google.verifier();
        let good = google.token();
        let parts: Vec<&str> = good.split('.').collect();
        let b64 = |v: &Value| URL_SAFE_NO_PAD.encode(v.to_string());

        // Someone else's key under the name of Google's.
        let forged = sign(OTHER_KEY, "key-1", &claims());
        assert!(wrong(v.verify(&forged).await).contains("signature isn't Google's"));

        // Google's signature over other claims.
        let mut other = claims();
        other["email"] = "attacker@example-project.iam.gserviceaccount.com".into();
        let swapped = format!("{}.{}.{}", parts[0], b64(&other), parts[2]);
        assert!(wrong(v.verify(&swapped).await).contains("signature isn't Google's"));

        // No signature at all, with and without saying so.
        let none = serde_json::json!({ "alg": "none", "kid": "key-1" });
        let unsigned = format!("{}.{}.", b64(&none), parts[1]);
        assert!(wrong(v.verify(&unsigned).await).contains("not RS256"));
        let cut = format!("{}.{}.", parts[0], parts[1]);
        assert!(wrong(v.verify(&cut).await).contains("signature isn't Google's"));

        // A shared-key signature made with the public key, which anyone has.
        let hs = serde_json::json!({ "alg": "HS256", "kid": "key-1" });
        let signed = format!("{}.{}", b64(&hs), parts[1]);
        let public = pair(KEY).public().as_ref().to_vec();
        let mac = ring::hmac::sign(
            &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &public),
            signed.as_bytes(),
        );
        let confused = format!("{signed}.{}", URL_SAFE_NO_PAD.encode(mac.as_ref()));
        assert!(wrong(v.verify(&confused).await).contains("not RS256"));

        // Things that aren't tokens.
        for junk in [
            "",
            "0123456789abcdef0123456789abcdef",
            "a.b",
            "a.b.c",
            "a.b.c.d",
            "eyJ.eyJ.sig",
        ] {
            wrong(v.verify(junk).await);
        }
        let long = format!("{good}{}", "A".repeat(MAX_TOKEN));
        assert!(wrong(v.verify(&long).await).contains("too long"));
        assert!(wrong(v.verify(&sign(KEY, "", &claims())).await).contains("doesn't name the key"));

        // Still one fetch: none of these made the server ask Google again.
        assert_eq!(v.verify(&good).await, Ok(()));
        assert_eq!(google.fetches.load(Relaxed), 1);
    }

    #[tokio::test]
    async fn the_key_list_is_renewed_when_google_changes_its_keys_but_not_on_demand() {
        let google = Issuer::start().await;
        let mut v = google.verifier();
        assert_eq!(v.verify(&google.token()).await, Ok(()));
        assert_eq!(google.fetches.load(Relaxed), 1);

        // Tokens naming keys nobody has: the list was fetched a moment ago,
        // so however many come, Google isn't asked again.
        for n in 0..20 {
            let unknown = sign(OTHER_KEY, &format!("made-up-{n}"), &claims());
            assert!(wrong(v.verify(&unknown).await).contains("a key Google doesn't list"));
        }
        assert_eq!(google.fetches.load(Relaxed), 1);

        // Google replaces its key. Once the gap has passed, a token signed
        // with the new one has the list fetched again, and is accepted.
        *google.list.lock().unwrap() =
            serde_json::json!({ "keys": [jwk(OTHER_KEY, "key-2"), jwk(KEY, "key-1")] });
        let rotated = sign(OTHER_KEY, "key-2", &claims());
        assert!(wrong(v.verify(&rotated).await).contains("a key Google doesn't list"));
        v.refetch_gap = Duration::ZERO;
        assert_eq!(v.verify(&rotated).await, Ok(()));
        assert_eq!(google.fetches.load(Relaxed), 2);
        assert_eq!(v.verify(&google.token()).await, Ok(()));

        // A key Google no longer lists stops counting.
        *google.list.lock().unwrap() = serde_json::json!({ "keys": [jwk(OTHER_KEY, "key-2")] });
        v.keys.lock().await.fresh_for = Duration::ZERO;
        assert!(wrong(v.verify(&google.token()).await).contains("a key Google doesn't list"));
        assert_eq!(v.verify(&rotated).await, Ok(()));
    }

    #[tokio::test]
    async fn without_googles_keys_nothing_is_accepted() {
        let google = Issuer::start().await;
        google.up.store(false, Relaxed);
        let mut v = google.verifier();
        v.refetch_gap = Duration::ZERO;
        let unavailable = |r: Result<(), Refusal>| matches!(r, Err(Refusal::Unavailable(_)));
        assert!(unavailable(v.verify(&google.token()).await));
        // A forged token is no better off.
        assert!(unavailable(
            v.verify(&sign(OTHER_KEY, "key-1", &claims())).await
        ));

        // Back up: accepted. Down again with the list due: the list from
        // before is used for a day, and then not at all.
        google.up.store(true, Relaxed);
        assert_eq!(v.verify(&google.token()).await, Ok(()));
        google.up.store(false, Relaxed);
        v.keys.lock().await.fresh_for = Duration::ZERO;
        assert_eq!(v.verify(&google.token()).await, Ok(()));
        let forged = sign(OTHER_KEY, "key-1", &claims());
        assert!(wrong(v.verify(&forged).await).contains("signature isn't Google's"));
        v.max_stale = Duration::ZERO;
        assert!(unavailable(v.verify(&google.token()).await));

        // A key list that isn't one is as good as none.
        google.up.store(true, Relaxed);
        let good = google.list.lock().unwrap().clone();
        for odd in [
            serde_json::json!({ "keys": [] }),
            serde_json::json!({ "keys": [{ "kty": "EC", "kid": "key-1", "x": "AA", "y": "AA" }] }),
            serde_json::json!({ "keys": [{ "kty": "RSA", "kid": "key-1", "use": "enc", "n": "AA", "e": "AQAB" }] }),
            serde_json::json!("not a list"),
        ] {
            *google.list.lock().unwrap() = odd.clone();
            let fresh = google.verifier();
            assert!(unavailable(fresh.verify(&google.token()).await), "{odd}");
        }
        *google.list.lock().unwrap() = good;
        assert_eq!(google.verifier().verify(&google.token()).await, Ok(()));
    }

    #[test]
    fn only_a_service_account_and_a_plain_audience_can_be_configured() {
        assert!(Verifier::google(EMAIL, AUDIENCE).is_ok());
        assert!(Verifier::google(&format!("  {} ", EMAIL.to_uppercase()), AUDIENCE).is_ok());
        for email in [
            "",
            "someone@gmail.com",
            "@x.iam.gserviceaccount.com",
            "no-at-sign",
            "a b@x.iam.gserviceaccount.com",
            "x@gserviceaccount.com.example.org",
        ] {
            assert!(Verifier::google(email, AUDIENCE).is_err(), "{email}");
        }
        for audience in ["", "two words", &"a".repeat(513)] {
            assert!(Verifier::google(EMAIL, audience).is_err(), "{audience}");
        }
        assert_eq!(
            Verifier::google(EMAIL, AUDIENCE).unwrap().certs_url,
            "https://www.googleapis.com/oauth2/v3/certs"
        );
    }

    #[test]
    fn reads_how_long_a_key_list_may_be_kept() {
        let secs = |v: &str| max_age(v).map(|d| d.as_secs());
        assert_eq!(
            secs("public, max-age=22316, must-revalidate, no-transform"),
            Some(22316)
        );
        assert_eq!(secs("max-age=60"), Some(60));
        assert_eq!(secs("no-store"), None);
        assert_eq!(secs("max-age=soon"), None);
    }

    #[test]
    fn tells_a_signed_token_from_the_other_tokens() {
        assert!(looks_like_token(
            "eyJhbGciOiJSUzI1NiJ9.eyJhdWQiOiJ4In0.c2ln"
        ));
        for other in [
            "",
            "0123456789abcdef0123456789abcdef",
            "eyJ.only-two",
            "a.b.c",
        ] {
            assert!(!looks_like_token(other), "{other}");
        }
    }
}
