//! geoip and geosite lists of the local proxy's rules (docs/decisions/proxy-full.md): text files of
//! MetaCubeX/meta-rules-dat, fetched when the saved rules name them, kept in `proxy-lists` next to the
//! database, refreshed weekly. A list that is not here yet makes its rule lines match nothing.
//!
//! The fetch goes straight out (Omni's own traffic never goes through the proxy). A download that
//! does not parse into a single entry does not replace the list already here.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::app_proxy_rules::{parse_geoip_list, parse_geosite_list, GeoKind, GeoLists};

/// Where the lists come from: `<base>/geoip/<code>.list`, `<base>/geosite/<code>.list`.
pub(crate) const LISTS_BASE: &str = "https://raw.githubusercontent.com/MetaCubeX/meta-rules-dat/meta/geo";
/// How old a list may be before it is fetched again.
pub(crate) const LIST_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// The largest list taken (the biggest country list is about half a megabyte; the biggest category a
/// few megabytes).
const LIST_MAX_BYTES: u64 = 32 * 1024 * 1024;
const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// What the editor shows about one list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GeoListView {
    pub kind: GeoKind,
    pub code: String,
    /// `ready`, `loading` or `failed`.
    pub state: String,
    /// Networks (geoip) or names (geosite) in it; 0 until it is here.
    pub entries: usize,
    pub updated_unix_ms: Option<i64>,
    pub error: Option<String>,
}

/// The folder of the lists for the database at `db_path`.
pub(crate) fn lists_dir(db_path: &str) -> omni_types::OmniResult<PathBuf> {
    omni_storage::ProfileFolder::ProxyLists.path(Path::new(db_path))
}

fn kind_text(kind: GeoKind) -> &'static str {
    match kind {
        GeoKind::Ip => "geoip",
        GeoKind::Site => "geosite",
    }
}

/// A list's file. The code is checked by the rules (letters, digits, `-_.@!`, no leading dot), so it
/// cannot leave the folder.
fn list_file(dir: &Path, kind: GeoKind, code: &str) -> PathBuf {
    dir.join(format!("{}-{code}.list", kind_text(kind)))
}

pub(crate) fn list_url(base: &str, kind: GeoKind, code: &str) -> String {
    format!("{}/{}/{code}.list", base.trim_end_matches('/'), kind_text(kind))
}

fn modified_unix_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    i64::try_from(modified.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_millis()).ok()
}

/// The lists of `named` that are here, parsed.
pub(crate) fn load_lists(dir: &Path, named: &BTreeSet<(GeoKind, String)>) -> GeoLists {
    let mut lists = GeoLists::default();
    for (kind, code) in named {
        let Ok(text) = std::fs::read_to_string(list_file(dir, *kind, code)) else {
            continue;
        };
        match kind {
            GeoKind::Ip => {
                lists.ip.insert(code.clone(), Arc::new(parse_geoip_list(&text)));
            }
            GeoKind::Site => {
                lists.site.insert(code.clone(), Arc::new(parse_geosite_list(&text)));
            }
        }
    }
    lists
}

/// The lists of `named` that are missing or older than `max_age` at `now`.
pub(crate) fn lists_to_fetch(dir: &Path, named: &BTreeSet<(GeoKind, String)>, now: SystemTime, max_age: Duration) -> Vec<(GeoKind, String)> {
    named
        .iter()
        .filter(|(kind, code)| {
            std::fs::metadata(list_file(dir, *kind, code))
                .and_then(|meta| meta.modified())
                .map_or(true, |modified| now.duration_since(modified).is_ok_and(|age| age > max_age))
        })
        .cloned()
        .collect()
}

/// Entries a list text yields (what a download must have at least one of).
fn entries_of(kind: GeoKind, text: &str) -> usize {
    match kind {
        GeoKind::Ip => parse_geoip_list(text).len(),
        GeoKind::Site => parse_geosite_list(text).len(),
    }
}

/// Fetch one list from `base` into `dir`: the whole body (bounded), checked to hold at least one
/// entry, written beside and moved into place. Blocking; never on a runtime worker.
pub(crate) fn fetch_list(base: &str, dir: &Path, kind: GeoKind, code: &str) -> Result<usize, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(FETCH_CONNECT_TIMEOUT)
        .timeout(FETCH_TIMEOUT)
        // The system proxy of Windows is not read (ureq does not), so this goes straight out.
        .build();
    let response = agent.get(&list_url(base, kind, code)).call().map_err(|error| match error {
        ureq::Error::Status(404, _) => "no such list".to_string(),
        ureq::Error::Status(status, _) => format!("the server answered {status}"),
        ureq::Error::Transport(transport) => format!("cannot reach the list server ({})", transport.kind()),
    })?;
    let mut body = Vec::new();
    response
        .into_reader()
        .take(LIST_MAX_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("the download broke off ({error})"))?;
    if body.len() as u64 > LIST_MAX_BYTES {
        return Err("the list is too large".to_string());
    }
    let text = String::from_utf8(body).map_err(|_| "the list is not text".to_string())?;
    let entries = entries_of(kind, &text);
    if entries == 0 {
        return Err("the list has no entries".to_string());
    }
    std::fs::create_dir_all(dir).map_err(|error| format!("cannot write the list ({error})"))?;
    let target = list_file(dir, kind, code);
    let partial = target.with_extension("list.part");
    std::fs::write(&partial, text.as_bytes()).map_err(|error| format!("cannot write the list ({error})"))?;
    std::fs::rename(&partial, &target).map_err(|error| format!("cannot write the list ({error})"))?;
    Ok(entries)
}

/// The editor's view of `named`: what is here (with its size and age), and what a running or failed
/// fetch says.
pub(crate) fn list_views(
    dir: &Path,
    named: &BTreeSet<(GeoKind, String)>,
    loading: &BTreeSet<(GeoKind, String)>,
    failed: &std::collections::BTreeMap<(GeoKind, String), String>,
) -> Vec<GeoListView> {
    named
        .iter()
        .map(|(kind, code)| {
            let path = list_file(dir, *kind, code);
            let entries = std::fs::read_to_string(&path).map(|text| entries_of(*kind, &text)).unwrap_or(0);
            let key = (*kind, code.clone());
            let state = if loading.contains(&key) {
                "loading"
            } else if entries > 0 {
                "ready"
            } else if failed.contains_key(&key) {
                "failed"
            } else {
                "loading"
            };
            GeoListView {
                kind: *kind,
                code: code.clone(),
                state: state.to_string(),
                entries,
                updated_unix_ms: modified_unix_ms(&path),
                error: failed.get(&key).cloned(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, Write as _};

    /// A one-request-at-a-time HTTP server on loopback that answers `path → (status, body)`.
    fn list_server(answers: Vec<(&'static str, u16, &'static str)>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let path = request.split_whitespace().nth(1).unwrap_or_default().to_string();
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap() <= 2 {
                        break;
                    }
                }
                let (status, body) = answers.iter().find(|(p, _, _)| *p == path).map_or((404, ""), |(_, status, body)| (*status, *body));
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        base
    }

    /// A folder removed when the test ends.
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A list is fetched into the folder and loaded from there; a missing, empty or failed download
    /// keeps what is here, and says why.
    #[test]
    fn a_list_is_fetched_checked_and_kept() {
        let base = list_server(vec![
            ("/geoip/zz.list", 200, "203.0.113.0/24\n2001:db8::/32\n"),
            ("/geosite/ads.list", 200, "+.ads.example\ntracker.example\n"),
            ("/geosite/empty.list", 200, "# nothing\n"),
            ("/geoip/broken.list", 500, ""),
        ]);
        let dir = std::env::temp_dir().join(format!("omni-proxy-lists-{}-{}", std::process::id(), crate::current_unix_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        let dir = Scratch(dir);
        assert_eq!(fetch_list(&base, dir.0.as_path(), GeoKind::Ip, "zz"), Ok(2));
        assert_eq!(fetch_list(&base, dir.0.as_path(), GeoKind::Site, "ads"), Ok(2));
        assert_eq!(fetch_list(&base, dir.0.as_path(), GeoKind::Site, "empty"), Err("the list has no entries".to_string()));
        assert_eq!(fetch_list(&base, dir.0.as_path(), GeoKind::Ip, "nope"), Err("no such list".to_string()));
        assert_eq!(fetch_list(&base, dir.0.as_path(), GeoKind::Ip, "broken"), Err("the server answered 500".to_string()));

        let named: BTreeSet<_> = [(GeoKind::Ip, "zz".to_string()), (GeoKind::Site, "ads".to_string()), (GeoKind::Ip, "nope".to_string())].into();
        let lists = load_lists(dir.0.as_path(), &named);
        assert!(lists.ip["zz"].contains("203.0.113.9".parse().unwrap()));
        assert!(!lists.ip.contains_key("nope"));
        assert_eq!(lists_to_fetch(dir.0.as_path(), &named, SystemTime::now(), LIST_MAX_AGE), vec![(GeoKind::Ip, "nope".to_string())]);
        let later = SystemTime::now() + LIST_MAX_AGE + Duration::from_secs(60);
        assert_eq!(lists_to_fetch(dir.0.as_path(), &named, later, LIST_MAX_AGE).len(), 3, "a week later all are stale");

        let failed = [((GeoKind::Ip, "nope".to_string()), "no such list".to_string())].into();
        let views = list_views(dir.0.as_path(), &named, &BTreeSet::new(), &failed);
        let states: Vec<_> = views.iter().map(|view| (view.code.as_str(), view.state.as_str(), view.entries)).collect();
        assert_eq!(states, vec![("nope", "failed", 0), ("zz", "ready", 2), ("ads", "ready", 2)]);
        assert_eq!(list_url("https://x/geo/", GeoKind::Site, "google@cn"), "https://x/geo/geosite/google@cn.list");
    }
}
