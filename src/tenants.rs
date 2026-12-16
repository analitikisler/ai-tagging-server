//! Multi-tenant hosting: each tenant owns one or more hostnames and its own
//! GA4 ids, site domains, script ids and origin check. Tenants live in a JSON
//! file the admin API edits and every instance re-reads when it changes.
//!
//! Sites share one server, so three things keep one from reaching another:
//! a site can have its own proxy secret, so the holder of one site's edge
//! proxy can't speak for another site; each site has a share of the
//! workers, so a flood on one leaves room for the others; and a site can
//! have a viewer token that reads its own hits and settings and nothing
//! else.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::container::{Container, Settings};
use crate::sandbox::{RunResult, Storage, TagOutcome};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tenant {
    /// Lowercase letters, digits and dashes.
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// Hostnames the tenant is served on, e.g. `example.com`.
    pub hosts: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// GA4 ids (`G-…`) hits are accepted for.
    pub measurement_ids: Vec<String>,
    /// GTM container and Google tag ids whose scripts are served.
    #[serde(default)]
    pub script_ids: Vec<String>,
    /// Domains whose pages may send hits. Empty means the request's host.
    #[serde(default)]
    pub site_domains: Vec<String>,
    /// `enforce` (when left out), `log` or `off`.
    #[serde(default = "enforce")]
    pub origin_check: String,
    /// The GA4 tag drops plain user-provided data before forwarding. On
    /// when left out.
    #[serde(default = "yes")]
    pub strip_user_data: bool,
    /// The GA4 client's optional features.
    #[serde(default)]
    pub features: crate::features::Features,
    /// The secret this site's own edge proxy sends in `x-proxy-secret`, 16
    /// characters or more. With one, only it speaks for this site's hosts:
    /// not the server's `PROXY_SECRET`, and not another site's. Without,
    /// the server's own applies. Saving a site without this field keeps the
    /// stored one; an empty one removes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_secret: Option<String>,
    /// A token that reads this site's hits and settings in the console and
    /// its API, and nothing else: 32 characters or more. Kept and removed
    /// like `proxy_secret`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer_token: Option<String>,
}

/// Fewest characters of a site's proxy secret and of its viewer token: the
/// same as the server's own `PROXY_SECRET` and `ADMIN_TOKEN`.
const MIN_PROXY_SECRET: usize = 16;
const MIN_VIEWER_TOKEN: usize = 32;

/// A secret as it is kept: trimmed, none when empty, and refused when it is
/// short or holds a blank or a control character.
fn secret(v: &mut Option<String>, min: usize, what: &str) -> Result<(), String> {
    *v = v
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    match v {
        Some(s)
            if s.chars().count() < min
                || s.len() > 256
                || s.chars().any(|c| c.is_whitespace() || c.is_control()) =>
        {
            Err(format!(
                "{what} must be {min} to 256 characters without spaces"
            ))
        }
        _ => Ok(()),
    }
}

/// A site as the console and the API show it: its secrets are never
/// returned, only whether each is set.
pub fn view(t: &Tenant) -> Value {
    let mut v = serde_json::to_value(t).unwrap_or_default();
    if let Some(m) = v.as_object_mut() {
        m.remove("proxy_secret");
        m.remove("viewer_token");
        m.insert("proxy_secret_set".into(), json!(t.proxy_secret.is_some()));
        m.insert("viewer_token_set".into(), json!(t.viewer_token.is_some()));
    }
    v
}

fn yes() -> bool {
    true
}
fn enforce() -> String {
    "enforce".into()
}

#[derive(Serialize, Deserialize, Default)]
struct FileFormat {
    #[serde(default)]
    tenants: Vec<Tenant>,
}

impl Tenant {
    /// Lowercases and trims, then checks every field. Multi-tenant servers
    /// never accept `*` as a measurement id: that would make a tenant an
    /// open relay.
    pub fn validate(&mut self) -> Result<(), String> {
        let slug = |s: &str| {
            !s.is_empty()
                && s.len() <= 40
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        self.id = self.id.trim().to_ascii_lowercase();
        if !slug(&self.id) {
            return Err("id must be 1-40 characters: a-z, 0-9 and dashes".into());
        }
        self.name = self.name.trim().to_string();
        self.hosts = clean(&self.hosts, |h| h.to_ascii_lowercase());
        self.measurement_ids = clean(&self.measurement_ids, |h| h.to_ascii_uppercase());
        self.script_ids = clean(&self.script_ids, |h| h.to_ascii_uppercase());
        self.site_domains = clean(&self.site_domains, |h| h.to_ascii_lowercase());
        if self.hosts.is_empty() {
            return Err("at least one host is required".into());
        }
        if self
            .hosts
            .iter()
            .chain(&self.site_domains)
            .any(|h| !hostname(h))
        {
            return Err("hosts and site domains must be plain hostnames".into());
        }
        if self.measurement_ids.is_empty() {
            return Err("at least one GA4 measurement id (G-…) is required".into());
        }
        if self.measurement_ids.iter().any(|m| !tag_id(m, "G-")) {
            return Err("measurement ids look like G-ABC123".into());
        }
        if self
            .script_ids
            .iter()
            .any(|m| !(tag_id(m, "G-") || tag_id(m, "GTM-")))
        {
            return Err("script ids look like GTM-ABC123 or G-ABC123".into());
        }
        if !matches!(self.origin_check.as_str(), "enforce" | "log" | "off") {
            return Err("origin_check must be enforce, log or off".into());
        }
        self.features.validate()?;
        secret(&mut self.proxy_secret, MIN_PROXY_SECRET, "proxy_secret")?;
        secret(&mut self.viewer_token, MIN_VIEWER_TOKEN, "viewer_token")?;
        Ok(())
    }

    fn container(&self) -> Container {
        Container::builtin_with(&Settings {
            script_ids: self.script_ids.clone(),
            measurement_ids: self.measurement_ids.clone(),
            site_domains: self.site_domains.clone(),
            origin_check: self.origin_check.clone(),
            strip_user_data: self.strip_user_data,
            max_event_value: None,
            features: self.features.clone(),
        })
    }
}

fn clean(v: &[String], f: impl Fn(&str) -> String) -> Vec<String> {
    let mut seen = HashSet::new();
    v.iter()
        .map(|s| f(s.trim()))
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect()
}

fn hostname(h: &str) -> bool {
    h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn tag_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|r| {
        !r.is_empty() && r.len() <= 20 && r.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// What a worker needs to run a hit for one tenant.
#[derive(Clone)]
pub struct Resolved {
    pub id: String,
    /// Changes whenever the tenant's settings do, so workers rebuild.
    pub generation: u64,
    pub container: Arc<Container>,
    pub storage: Storage,
    pub stats: Arc<TenantStats>,
    /// This site's share of the workers, when several sites share them.
    pub share: Option<Arc<Share>>,
}

/// Hits of one site that wait for a place, for each place it has: past
/// that the site is answered busy, and nobody else is.
const WAITING_PER_PLACE: usize = 16;

/// One site's share of the workers. Its hits take a place while they run
/// (queued for a worker included); when all its places are taken the next
/// ones wait here, in its own line, where they hold no worker and stand in
/// nobody else's way. A flood on one site so fills its own places and its
/// own line, and the other sites' hits still find a worker.
pub struct Share {
    places: Arc<Semaphore>,
    waiting: AtomicUsize,
    room: usize,
}

impl Share {
    pub fn new(places: usize) -> Self {
        let places = places.max(1);
        Share {
            places: Arc::new(Semaphore::new(places)),
            waiting: AtomicUsize::new(0),
            room: places * WAITING_PER_PLACE,
        }
    }

    /// A place for one hit, held until the permit is dropped. Waits for one
    /// when all are taken, and gives None when the line is full too: the
    /// site is busy. A caller that goes away while waiting leaves the line.
    pub async fn admit(&self) -> Option<OwnedSemaphorePermit> {
        if let Ok(place) = self.places.clone().try_acquire_owned() {
            return Some(place);
        }
        struct InLine<'a>(&'a AtomicUsize);
        impl Drop for InLine<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Relaxed);
            }
        }
        if self.waiting.fetch_add(1, Relaxed) >= self.room {
            self.waiting.fetch_sub(1, Relaxed);
            return None;
        }
        let _in_line = InLine(&self.waiting);
        self.places.clone().acquire_owned().await.ok()
    }

    #[cfg(test)]
    pub fn waiting(&self) -> usize {
        self.waiting.load(Relaxed)
    }
}

#[derive(Default)]
pub struct TenantStats {
    pub requests: AtomicU64,
    pub events: AtomicU64,
    pub status_2xx: AtomicU64,
    pub status_4xx: AtomicU64,
    pub status_5xx: AtomicU64,
    pub tag_failures: AtomicU64,
    pub tags_total: AtomicU64,
    pub sends_ok: AtomicU64,
    pub sends_failed: AtomicU64,
    pub tag_skips: AtomicU64,
    pub unclaimed: AtomicU64,
    /// Hits answered busy because the site's own places and line were full.
    pub refused_busy: AtomicU64,
}

impl TenantStats {
    pub fn record(&self, r: &RunResult) {
        self.requests.fetch_add(1, Relaxed);
        self.events.fetch_add(r.events.len() as u64, Relaxed);
        let class = match r.response.status {
            200..=299 => Some(&self.status_2xx),
            400..=499 => Some(&self.status_4xx),
            500..=599 => Some(&self.status_5xx),
            _ => None,
        };
        if let Some(c) = class {
            c.fetch_add(1, Relaxed);
        }
        if r.claimed_by.is_none() {
            self.unclaimed.fetch_add(1, Relaxed);
        }
        let failed = r.tags.iter().filter(|t| t.outcome.went_wrong()).count();
        self.tag_failures.fetch_add(failed as u64, Relaxed);
        self.tags_total.fetch_add(r.tags.len() as u64, Relaxed);
        let ok = r.sends.iter().filter(|s| s.accepted()).count();
        self.sends_ok.fetch_add(ok as u64, Relaxed);
        self.sends_failed
            .fetch_add((r.sends.len() - ok) as u64, Relaxed);
        let skipped = r
            .tags
            .iter()
            .filter(|t| t.outcome == TagOutcome::Skipped)
            .count();
        self.tag_skips.fetch_add(skipped as u64, Relaxed);
    }

    fn snapshot(&self) -> Value {
        json!({
            "requests": self.requests.load(Relaxed),
            "events": self.events.load(Relaxed),
            "status_2xx": self.status_2xx.load(Relaxed),
            "status_4xx": self.status_4xx.load(Relaxed),
            "status_5xx": self.status_5xx.load(Relaxed),
            "unclaimed": self.unclaimed.load(Relaxed),
            "tag_failures": self.tag_failures.load(Relaxed),
            "tags_total": self.tags_total.load(Relaxed),
            "sends_ok": self.sends_ok.load(Relaxed),
            "sends_failed": self.sends_failed.load(Relaxed),
            "tag_skips": self.tag_skips.load(Relaxed),
            "refused_busy": self.refused_busy.load(Relaxed),
        })
    }
}

struct Live {
    tenant: Tenant,
    resolved: Resolved,
}

#[derive(Default)]
struct State {
    by_id: HashMap<String, Live>,
    by_host: HashMap<String, String>,
    modified: Option<SystemTime>,
}

pub struct Tenants {
    path: PathBuf,
    state: RwLock<State>,
    /// Storage and counters outlive edits of a tenant, and go when it is deleted.
    storage: Mutex<HashMap<String, Storage>>,
    stats: Mutex<HashMap<String, Arc<TenantStats>>>,
    /// Each site's share of the workers, kept like its storage.
    shares: Mutex<HashMap<String, Arc<Share>>>,
    /// Hits one site may have running at once; None sets no share.
    places: Option<usize>,
    generation: AtomicU64,
    /// Serialises admin writes.
    write: Mutex<()>,
}

impl Tenants {
    /// Sites that share the workers without a share each.
    #[cfg(test)]
    pub fn open(path: &Path) -> Result<Arc<Self>, String> {
        Self::open_with(path, None)
    }

    /// `places` is how many hits one site may have running at once.
    pub fn open_with(path: &Path, places: Option<usize>) -> Result<Arc<Self>, String> {
        let t = Arc::new(Tenants {
            path: path.to_path_buf(),
            state: RwLock::new(State::default()),
            storage: Mutex::default(),
            stats: Mutex::default(),
            shares: Mutex::default(),
            places,
            generation: AtomicU64::new(1),
            write: Mutex::default(),
        });
        if !path.exists() {
            t.save(&[])?;
        }
        t.reload()?;
        Ok(t)
    }

    fn read_file(&self) -> Result<(Vec<Tenant>, Option<SystemTime>), String> {
        let text = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        let modified = std::fs::metadata(&self.path)
            .and_then(|m| m.modified())
            .ok();
        let file: FileFormat =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", self.path.display()))?;
        let mut tenants = file.tenants;
        check_all(&mut tenants)?;
        Ok((tenants, modified))
    }

    /// Re-reads the file. A file that doesn't validate is refused and the
    /// tenants already running stay as they are.
    pub fn reload(&self) -> Result<(), String> {
        let (tenants, modified) = self.read_file()?;
        self.install(tenants, modified);
        Ok(())
    }

    /// Reloads when another instance or a person changed the file.
    pub fn reload_if_changed(&self) {
        let modified = std::fs::metadata(&self.path)
            .and_then(|m| m.modified())
            .ok();
        if modified == self.state.read().expect("tenants").modified {
            return;
        }
        match self.reload() {
            Ok(()) => tracing::info!("tenants reloaded from {}", self.path.display()),
            Err(e) => {
                // Remember the bad version so the warning isn't repeated.
                self.state.write().expect("tenants").modified = modified;
                tracing::warn!("tenants file not reloaded: {e}");
            }
        }
    }

    fn install(&self, tenants: Vec<Tenant>, modified: Option<SystemTime>) {
        let mut state = self.state.write().expect("tenants");
        let mut next = State {
            modified,
            ..Default::default()
        };
        for t in tenants {
            // Unchanged tenants keep their generation, so workers keep their
            // compiled runtimes.
            let generation = match state.by_id.get(&t.id) {
                Some(old) if old.tenant == t => old.resolved.generation,
                _ => self.generation.fetch_add(1, Relaxed),
            };
            let storage = self
                .storage
                .lock()
                .expect("storage")
                .entry(t.id.clone())
                .or_default()
                .clone();
            let stats = self
                .stats
                .lock()
                .expect("stats")
                .entry(t.id.clone())
                .or_default()
                .clone();
            let share = self.places.map(|places| {
                self.shares
                    .lock()
                    .expect("shares")
                    .entry(t.id.clone())
                    .or_insert_with(|| Arc::new(Share::new(places)))
                    .clone()
            });
            let resolved = match state.by_id.get(&t.id) {
                Some(old) if old.tenant == t => old.resolved.clone(),
                _ => Resolved {
                    id: t.id.clone(),
                    generation,
                    container: Arc::new(t.container()),
                    storage,
                    stats,
                    share,
                },
            };
            if t.enabled {
                for h in &t.hosts {
                    next.by_host.insert(h.clone(), t.id.clone());
                }
            }
            next.by_id.insert(
                t.id.clone(),
                Live {
                    tenant: t,
                    resolved,
                },
            );
        }
        // A deleted tenant's storage and counters go with it, so a tenant
        // that later takes its id starts clean.
        self.storage
            .lock()
            .expect("storage")
            .retain(|id, _| next.by_id.contains_key(id));
        self.stats
            .lock()
            .expect("stats")
            .retain(|id, _| next.by_id.contains_key(id));
        self.shares
            .lock()
            .expect("shares")
            .retain(|id, _| next.by_id.contains_key(id));
        *state = next;
    }

    /// The secret that speaks for `host`, when the site it belongs to has
    /// one of its own.
    pub fn proxy_secret_for(&self, host: &str) -> Option<String> {
        let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
        let state = self.state.read().expect("tenants");
        let id = state.by_host.get(host.trim_end_matches('.'))?;
        state.by_id.get(id)?.tenant.proxy_secret.clone()
    }

    /// The site whose viewer token this is, if it is one and the site is on.
    /// Every site's token is compared, each without stopping at the first
    /// difference, so the time taken says nothing about any of them.
    pub fn viewer(&self, token: &str) -> Option<String> {
        let state = self.state.read().expect("tenants");
        let mut found = None;
        for live in state.by_id.values().filter(|l| l.tenant.enabled) {
            if let Some(t) = &live.tenant.viewer_token
                && crate::request::same(token, t)
            {
                found = Some(live.tenant.id.clone());
            }
        }
        found
    }

    /// The tenant serving a request's `Host` header, if it is enabled.
    pub fn resolve(&self, host: &str) -> Option<Resolved> {
        let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
        let state = self.state.read().expect("tenants");
        let id = state.by_host.get(host.trim_end_matches('.'))?;
        state.by_id.get(id).map(|l| l.resolved.clone())
    }

    /// The tenant with this id, enabled or not.
    pub fn get(&self, id: &str) -> Option<Resolved> {
        let state = self.state.read().expect("tenants");
        state.by_id.get(id).map(|l| l.resolved.clone())
    }

    pub fn list(&self) -> Vec<Tenant> {
        let state = self.state.read().expect("tenants");
        let mut v: Vec<Tenant> = state.by_id.values().map(|l| l.tenant.clone()).collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    pub fn stats(&self) -> Value {
        let state = self.state.read().expect("tenants");
        let mut out = serde_json::Map::new();
        for (id, live) in &state.by_id {
            out.insert(id.clone(), live.resolved.stats.snapshot());
        }
        Value::Object(out)
    }

    /// Adds a tenant, or replaces the one with the same id (`create` makes
    /// replacing an error).
    ///
    /// A secret the caller leaves out is kept as stored, so a site saved
    /// from what the API showed (which never holds them) keeps its own; an
    /// empty one removes it.
    pub fn put(&self, mut tenant: Tenant, create: bool) -> Result<Tenant, String> {
        let _guard = self.write.lock().expect("write");
        // Pick up edits made to the file by hand before changing it.
        self.reload_if_changed();
        let mut all = self.list();
        let id = tenant.id.trim().to_ascii_lowercase();
        if let Some(old) = all.iter().find(|t| t.id == id) {
            if tenant.proxy_secret.is_none() {
                tenant.proxy_secret = old.proxy_secret.clone();
            }
            if tenant.viewer_token.is_none() {
                tenant.viewer_token = old.viewer_token.clone();
            }
        }
        tenant.validate()?;
        let exists = all.iter().any(|t| t.id == tenant.id);
        if create && exists {
            return Err(format!("tenant {} already exists", tenant.id));
        }
        all.retain(|t| t.id != tenant.id);
        all.push(tenant.clone());
        check_all(&mut all)?;
        self.save(&all)?;
        let modified = std::fs::metadata(&self.path)
            .and_then(|m| m.modified())
            .ok();
        self.install(all, modified);
        Ok(tenant)
    }

    pub fn delete(&self, id: &str) -> Result<bool, String> {
        let _guard = self.write.lock().expect("write");
        self.reload_if_changed();
        let mut all = self.list();
        let before = all.len();
        all.retain(|t| t.id != id);
        if all.len() == before {
            return Ok(false);
        }
        self.save(&all)?;
        let modified = std::fs::metadata(&self.path)
            .and_then(|m| m.modified())
            .ok();
        self.install(all, modified);
        Ok(true)
    }

    fn save(&self, tenants: &[Tenant]) -> Result<(), String> {
        let text = serde_json::to_string_pretty(&json!({ "tenants": tenants }))
            .map_err(|e| e.to_string())?;
        crate::store::save(&self.path, &text)
    }
}

/// Validates every tenant and makes sure ids and hosts are unique.
fn check_all(tenants: &mut [Tenant]) -> Result<(), String> {
    let mut ids = HashSet::new();
    let mut hosts: HashMap<String, String> = HashMap::new();
    let mut tokens: HashMap<String, String> = HashMap::new();
    for t in tenants.iter_mut() {
        t.validate().map_err(|e| format!("tenant {}: {e}", t.id))?;
        if !ids.insert(t.id.clone()) {
            return Err(format!("tenant {} appears twice", t.id));
        }
        // A token names one site: two sites with the same one would give
        // either's holder the other's hits.
        if let Some(token) = &t.viewer_token
            && let Some(other) = tokens.insert(token.clone(), t.id.clone())
        {
            return Err(format!(
                "tenants {other} and {} have the same viewer_token",
                t.id
            ));
        }
        for h in &t.hosts {
            if let Some(other) = hosts.insert(h.clone(), t.id.clone()) {
                return Err(format!("host {h} belongs to both {other} and {}", t.id));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant(id: &str, host: &str) -> Tenant {
        Tenant {
            id: id.into(),
            name: String::new(),
            hosts: vec![host.into()],
            enabled: true,
            measurement_ids: vec!["g-abc123".into()],
            script_ids: vec![],
            site_domains: vec![],
            origin_check: "log".into(),
            strip_user_data: false,
            features: Default::default(),
            proxy_secret: None,
            viewer_token: None,
        }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tenants-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("tenants.json")
    }

    #[test]
    fn a_sites_secrets_are_checked_kept_and_never_shown() {
        let path = temp("secrets");
        let _ = std::fs::remove_file(&path);
        let t = Tenants::open(&path).unwrap();
        const SECRET: &str = "proxy-secret-of-shop-0001";
        const TOKEN: &str = "viewer-token-of-shop-0123456789abcdef";

        // Too short, or with a blank in it: refused.
        for (secret, token) in [
            (Some("short"), None),
            (None, Some("short-token")),
            (Some("has a blank in it, long enough"), None),
        ] {
            let mut bad = tenant("shop", "shop.example");
            bad.proxy_secret = secret.map(String::from);
            bad.viewer_token = token.map(String::from);
            assert!(t.put(bad, true).is_err(), "{secret:?} {token:?}");
        }

        let mut shop = tenant("shop", "shop.example");
        shop.proxy_secret = Some(format!(" {SECRET} "));
        shop.viewer_token = Some(TOKEN.into());
        let saved = t.put(shop, true).unwrap();
        assert_eq!(saved.proxy_secret.as_deref(), Some(SECRET));
        assert_eq!(
            t.proxy_secret_for("Shop.Example:443").as_deref(),
            Some(SECRET)
        );
        assert_eq!(t.proxy_secret_for("other.example"), None);
        assert_eq!(t.viewer(TOKEN).as_deref(), Some("shop"));
        assert_eq!(t.viewer("viewer-token-of-nobody-0123456789abcdef"), None);

        // What the console is shown never holds either, only that they are set.
        let shown = view(&saved);
        assert!(!shown.to_string().contains(SECRET) && !shown.to_string().contains(TOKEN));
        assert_eq!(shown["proxy_secret_set"], true);
        assert_eq!(shown["viewer_token_set"], true);
        assert_eq!(shown["hosts"][0], "shop.example");

        // Saved again from what was shown (no secrets in it), both stay.
        let mut edit = tenant("shop", "shop.example");
        edit.name = "Shop".into();
        t.put(edit, false).unwrap();
        assert_eq!(t.proxy_secret_for("shop.example").as_deref(), Some(SECRET));
        assert_eq!(t.viewer(TOKEN).as_deref(), Some("shop"));
        // They are in the file every instance reads, and survive a reload.
        let again = Tenants::open(&path).unwrap();
        assert_eq!(again.viewer(TOKEN).as_deref(), Some("shop"));

        // Sent empty, one is removed; the other stays.
        let mut edit = tenant("shop", "shop.example");
        edit.viewer_token = Some(String::new());
        let saved = t.put(edit, false).unwrap();
        assert_eq!(saved.viewer_token, None);
        assert_eq!(t.viewer(TOKEN), None);
        assert_eq!(t.proxy_secret_for("shop.example").as_deref(), Some(SECRET));

        // A token names one site: a second site can't have the same one.
        let mut edit = tenant("shop", "shop.example");
        edit.viewer_token = Some(TOKEN.into());
        t.put(edit, false).unwrap();
        let mut other = tenant("other", "other.example");
        other.viewer_token = Some(TOKEN.into());
        assert!(
            t.put(other, true)
                .unwrap_err()
                .contains("same viewer_token")
        );
        // A site that is turned off has no viewer.
        let mut off = tenant("shop", "shop.example");
        off.enabled = false;
        t.put(off, false).unwrap();
        assert_eq!(t.viewer(TOKEN), None);
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn a_site_has_its_own_places_and_its_own_line() {
        let path = temp("share");
        let _ = std::fs::remove_file(&path);
        let t = Tenants::open_with(&path, Some(2)).unwrap();
        t.put(tenant("a", "a.example"), true).unwrap();
        t.put(tenant("b", "b.example"), true).unwrap();
        let a = t.resolve("a.example").unwrap().share.unwrap();
        let b = t.resolve("b.example").unwrap().share.unwrap();

        // Site A takes both its places. Site B's are untouched.
        let first = a.admit().await.unwrap();
        let _second = a.admit().await.unwrap();
        let _other = b.admit().await.unwrap();

        // A's next hits wait in A's line: 16 for each place, no more.
        let mut waiting = Vec::new();
        for _ in 0..32 {
            let a = a.clone();
            waiting.push(tokio::spawn(async move { a.admit().await.is_some() }));
        }
        while a.waiting() < 32 {
            tokio::task::yield_now().await;
        }
        assert!(a.admit().await.is_none(), "the line is full: busy");
        assert!(b.admit().await.is_some(), "another site is not");

        // One that gives up leaves the line; a place given back goes to
        // the next in it.
        waiting.pop().unwrap().abort();
        while a.waiting() > 31 {
            tokio::task::yield_now().await;
        }
        drop(first);
        while a.waiting() > 30 {
            tokio::task::yield_now().await;
        }
        for w in waiting {
            w.abort();
        }

        // The share is the site's, not the settings': an edit keeps it, and
        // a site deleted and made again starts with a new one.
        let mut edit = tenant("a", "a.example");
        edit.name = "A".into();
        t.put(edit, false).unwrap();
        assert!(Arc::ptr_eq(
            &a,
            &t.resolve("a.example").unwrap().share.unwrap()
        ));
        t.delete("a").unwrap();
        t.put(tenant("a", "a.example"), true).unwrap();
        assert!(!Arc::ptr_eq(
            &a,
            &t.resolve("a.example").unwrap().share.unwrap()
        ));

        // Without a number of places, sites share the workers as before.
        let none = Tenants::open(&temp("share-none")).unwrap();
        none.put(tenant("a", "a.example"), true).unwrap();
        assert!(none.resolve("a.example").unwrap().share.is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_tenant_that_says_nothing_is_protected() {
        let mut t: Tenant = serde_json::from_value(json!({
            "id": "shop", "hosts": ["example.com"], "measurement_ids": ["G-ABC123"]
        }))
        .unwrap();
        t.validate().unwrap();
        assert_eq!(t.origin_check, "enforce");
        assert!(t.strip_user_data);
        let c = t.container();
        assert_eq!(c.clients[0].data["originCheck"], "enforce");
        assert!(c.tags[0].data.get("stripUserData").is_none());

        // Written out, the choice is kept.
        let mut t: Tenant = serde_json::from_value(json!({
            "id": "shop", "hosts": ["example.com"], "measurement_ids": ["G-ABC123"],
            "origin_check": "log", "strip_user_data": false
        }))
        .unwrap();
        t.validate().unwrap();
        let c = t.container();
        assert_eq!(c.clients[0].data["originCheck"], "log");
        assert_eq!(c.tags[0].data["stripUserData"], false);
    }

    #[test]
    fn validates_and_normalises() {
        let mut t = tenant("Shop-1", "Example.COM");
        t.validate().unwrap();
        assert_eq!(t.id, "shop-1");
        assert_eq!(t.hosts, ["example.com"]);
        assert_eq!(t.measurement_ids, ["G-ABC123"]);

        let mut t = tenant("a", "example.com");
        t.measurement_ids = vec!["*".into()];
        assert!(t.validate().is_err());
        let mut t = tenant("a", "exa mple.com");
        assert!(t.validate().is_err());
        let mut t = tenant("a/b", "example.com");
        assert!(t.validate().is_err());
        let mut t = tenant("a", "example.com");
        t.origin_check = "maybe".into();
        assert!(t.validate().is_err());
    }

    #[test]
    fn routes_by_host_and_persists() {
        let path = temp("routes");
        let _ = std::fs::remove_file(&path);
        let tenants = Tenants::open(&path).unwrap();
        assert!(tenants.resolve("example.com").is_none());
        tenants.put(tenant("one", "example.com"), true).unwrap();
        let mut two = tenant("two", "other.org");
        two.enabled = false;
        tenants.put(two, true).unwrap();
        assert_eq!(tenants.resolve("EXAMPLE.com:443").unwrap().id, "one");
        assert!(tenants.resolve("other.org").is_none(), "disabled");
        assert!(tenants.resolve("unknown.net").is_none());

        // A second instance reads the same file.
        let again = Tenants::open(&path).unwrap();
        assert_eq!(again.list().len(), 2);
        assert!(again.resolve("example.com").is_some());
    }

    #[test]
    fn host_belongs_to_one_tenant() {
        let tenants = Tenants::open(&temp("dupes")).unwrap();
        tenants.put(tenant("one", "example.com"), true).unwrap();
        assert!(tenants.put(tenant("two", "example.com"), true).is_err());
        assert!(
            tenants.put(tenant("one", "x.com"), true).is_err(),
            "create refuses replace"
        );
        assert_eq!(tenants.list().len(), 1);
    }

    #[test]
    fn edit_bumps_generation_and_delete_works() {
        let tenants = Tenants::open(&temp("edit")).unwrap();
        tenants.put(tenant("one", "example.com"), true).unwrap();
        let g1 = tenants.resolve("example.com").unwrap().generation;
        tenants.put(tenant("one", "example.com"), false).unwrap();
        assert_eq!(tenants.resolve("example.com").unwrap().generation, g1);
        let mut changed = tenant("one", "example.com");
        changed.origin_check = "enforce".into();
        tenants.put(changed, false).unwrap();
        assert_ne!(tenants.resolve("example.com").unwrap().generation, g1);
        assert!(tenants.delete("one").unwrap());
        assert!(!tenants.delete("one").unwrap());
        assert!(tenants.resolve("example.com").is_none());
    }

    #[test]
    fn bad_file_keeps_running_tenants() {
        let path = temp("bad");
        let _ = std::fs::remove_file(&path);
        let tenants = Tenants::open(&path).unwrap();
        tenants.put(tenant("one", "example.com"), true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, "{ not json").unwrap();
        tenants.reload_if_changed();
        assert!(tenants.resolve("example.com").is_some());
    }
}
