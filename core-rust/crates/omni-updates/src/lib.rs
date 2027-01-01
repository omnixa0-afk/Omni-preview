//! New releases from GitHub (docs/decisions/updates-from-github.md): what is out, whether the owner of
//! the release key signed it, and its file, fetched and checked. Installing is the shell's.
//!
//! GitHub only delivers. A release is taken by `omni-update.json`, signed with the key the Android package
//! is signed with; the listing of releases names tags and nothing more.

use std::cmp::Ordering;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

const LISTING: &str = "https://api.github.com/repos/omnixa0-afk/Omni-preview/releases?per_page=20";
const DOWNLOADS: &str = "https://github.com/omnixa0-afk/Omni-preview/releases/download";
/// The release key's public half, PKCS#1.
const RELEASE_KEY: &[u8] = include_bytes!("release-key.der");

const RELEASE_FILE: &str = "omni-update.json";
const SIGNATURE_FILE: &str = "omni-update.json.sig";
/// What the signed file says it is: the key signs other things too.
const PURPOSE: &str = "omni-update-v1";

const LISTING_MAX_BYTES: u64 = 4 * 1024 * 1024;
const RELEASE_FILE_MAX_BYTES: u64 = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Between two reads, not for the whole file: a slow line is not a broken one.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A version as the releases name it: `0.3.1-alpha`. A release without a suffix is newer than the ones
/// with one before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    numbers: [u32; 3],
    suffix: Option<String>,
}

impl Version {
    /// Build metadata (`+commit`) is dropped. None: not a version of ours.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.split('+').next()?;
        let (numbers, suffix) = match text.split_once('-') {
            Some((numbers, suffix)) => (numbers, Some(suffix)),
            None => (text, None),
        };
        if suffix.is_some_and(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')) {
            return None;
        }
        let parts: Vec<u32> = numbers
            .split('.')
            .map(|part| part.bytes().all(|b| b.is_ascii_digit()).then(|| part.parse().ok()).flatten())
            .collect::<Option<_>>()?;
        Some(Self { numbers: parts.try_into().ok()?, suffix: suffix.map(str::to_string) })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.numbers.cmp(&other.numbers).then_with(|| match (&self.suffix, &other.suffix) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => a.cmp(b),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The signed file of a release.
#[derive(Debug, Deserialize)]
struct ReleaseFile {
    purpose: String,
    version: String,
    /// By language: what is new, in a few lines.
    #[serde(default)]
    notes: std::collections::BTreeMap<String, String>,
    /// By platform: `windows-x64`, `android-arm64`.
    files: std::collections::BTreeMap<String, FileEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct FileEntry {
    name: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct Listed {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<ListedAsset>,
}

#[derive(Deserialize)]
struct ListedAsset {
    name: String,
}

/// A newer release, its signature checked.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Offer {
    pub version: String,
    pub notes: String,
    pub size: u64,
    #[serde(skip)]
    sha256: String,
    #[serde(skip)]
    url: String,
}

/// Where releases come from and whose signature they carry.
pub struct Source {
    listing: String,
    downloads: String,
    key: Vec<u8>,
    agent: ureq::Agent,
}

impl Source {
    pub fn github() -> Self {
        Self::at(LISTING.to_string(), DOWNLOADS.to_string(), RELEASE_KEY.to_vec(), true)
    }

    /// STANDS ONLY: releases of another place, signed with another key (PKCS#1); plain HTTP is allowed.
    pub fn at_a_stand(base: &str, key: Vec<u8>) -> Self {
        Self::at(format!("{base}/list"), base.to_string(), key, false)
    }

    fn at(listing: String, downloads: String, key: Vec<u8>, https_only: bool) -> Self {
        // The system proxy is not read (ureq does not), so this goes straight out.
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout_read(READ_TIMEOUT)
            .https_only(https_only)
            .user_agent("Omni")
            .build();
        Self { listing, downloads, key, agent }
    }

    /// The newest release for `platform` above `current`, or none. `language`: `ru`, `en`, `de`; English
    /// where the notes have no such one.
    pub fn check(&self, platform: &str, current: &str, language: &str) -> Result<Option<Offer>, String> {
        let current = Version::parse(current).ok_or("this build has no release version")?;
        let listing = self.read(&self.listing, LISTING_MAX_BYTES)?;
        let listed: Vec<Listed> = serde_json::from_slice(&listing).map_err(|error| format!("the release list: {error}"))?;
        let mut newer: Vec<(Version, String)> = listed
            .into_iter()
            .filter(|release| !release.draft)
            .filter(|release| [RELEASE_FILE, SIGNATURE_FILE].iter().all(|name| release.assets.iter().any(|asset| asset.name == *name)))
            .filter_map(|release| Some((Version::parse(release.tag_name.strip_prefix('v')?)?, release.tag_name)))
            .filter(|(version, _)| *version > current)
            .collect();
        newer.sort_by(|(a, _), (b, _)| b.cmp(a));
        // One without a file for this platform, or that does not check out, does not hide an older good one.
        let mut refused = None;
        for (version, tag) in newer {
            match self.offer(platform, &version, &tag, language) {
                Ok(Some(offer)) => return Ok(Some(offer)),
                Ok(None) => {}
                Err(error) => refused = refused.or(Some(format!("{tag}: {error}"))),
            }
        }
        refused.map_or(Ok(None), Err)
    }

    fn offer(&self, platform: &str, version: &Version, tag: &str, language: &str) -> Result<Option<Offer>, String> {
        let base = format!("{}/{tag}", self.downloads);
        let signed = self.read(&format!("{base}/{RELEASE_FILE}"), RELEASE_FILE_MAX_BYTES)?;
        let signature = self.read(&format!("{base}/{SIGNATURE_FILE}"), RELEASE_FILE_MAX_BYTES)?;
        ring::signature::UnparsedPublicKey::new(&ring::signature::RSA_PKCS1_2048_8192_SHA256, &self.key)
            .verify(&signed, &signature)
            .map_err(|_| "the signature is not the release key's")?;
        let mut file: ReleaseFile = serde_json::from_slice(&signed).map_err(|error| format!("{RELEASE_FILE}: {error}"))?;
        if file.purpose != PURPOSE {
            return Err("signed for something else".to_string());
        }
        // An old signed file put under a new tag would install the old version as the new one.
        if Version::parse(&file.version).as_ref() != Some(version) {
            return Err(format!("signed as {}", file.version));
        }
        let Some(entry) = file.files.remove(platform) else { return Ok(None) };
        let plain_name = !entry.name.starts_with('.')
            && entry.name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        if !plain_name || entry.size == 0 || hex::decode(&entry.sha256).map_or(true, |hash| hash.len() != 32) {
            return Err(format!("{RELEASE_FILE}: the entry of {platform} is not usable"));
        }
        let notes = file.notes.remove(language).or_else(|| file.notes.remove("en")).unwrap_or_default();
        Ok(Some(Offer {
            version: file.version,
            notes,
            size: entry.size,
            sha256: entry.sha256.to_ascii_lowercase(),
            url: format!("{base}/{}", entry.name),
        }))
    }

    fn read(&self, url: &str, at_most: u64) -> Result<Vec<u8>, String> {
        let mut body = Vec::new();
        self.get(url, 0)?
            .into_reader()
            .take(at_most + 1)
            .read_to_end(&mut body)
            .map_err(|error| format!("the answer broke off ({error})"))?;
        if body.len() as u64 > at_most {
            return Err("the answer is too large".to_string());
        }
        Ok(body)
    }

    fn get(&self, url: &str, from: u64) -> Result<ureq::Response, String> {
        let mut request = self.agent.get(url);
        if from > 0 {
            request = request.set("Range", &format!("bytes={from}-"));
        }
        request.call().map_err(|error| match error {
            ureq::Error::Status(status, _) => format!("the server answered {status}"),
            ureq::Error::Transport(transport) => format!("cannot reach the server ({})", transport.kind()),
        })
    }

    /// The offer's file at `to`, checked. It grows beside it as `<to>.part`, which a later call goes on
    /// from. `progress` gets the bytes that are here and answers whether to go on.
    pub fn fetch(&self, offer: &Offer, to: &Path, progress: &mut dyn FnMut(u64) -> bool) -> Result<(), String> {
        if is_whole(offer, to) {
            return Ok(());
        }
        let part = {
            let mut name = to.as_os_str().to_owned();
            name.push(".part");
            std::path::PathBuf::from(name)
        };
        let disk = |error: std::io::Error| format!("cannot write the file ({error})");
        let mut have = std::fs::metadata(&part).map_or(0, |meta| meta.len());
        if have > offer.size {
            std::fs::remove_file(&part).map_err(disk)?;
            have = 0;
        }
        if have < offer.size {
            let response = self.get(&offer.url, have)?;
            // A server that does not know ranges sends the whole file.
            if response.status() != 206 {
                have = 0;
            }
            let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&part).map_err(disk)?;
            file.set_len(have).map_err(disk)?;
            std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(have)).map_err(disk)?;
            let mut body = response.into_reader().take(offer.size - have);
            let mut chunk = vec![0u8; 256 * 1024];
            while progress(have) {
                let read = body.read(&mut chunk).map_err(|error| format!("the download broke off ({error})"))?;
                if read == 0 {
                    break;
                }
                file.write_all(&chunk[..read]).map_err(disk)?;
                have += read as u64;
            }
            file.sync_all().map_err(disk)?;
        }
        if have < offer.size {
            return Err("the download stopped".to_string());
        }
        // The part may be of another build under the same name: then it goes, and the next try starts anew.
        if !is_whole(offer, &part) {
            std::fs::remove_file(&part).map_err(disk)?;
            return Err("the file is not the signed one".to_string());
        }
        std::fs::rename(&part, to).map_err(disk)
    }
}

/// Whether the file at `path` is the one the offer names. Asked again right before it is installed.
pub fn is_whole(offer: &Offer, path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    if file.metadata().map_or(true, |meta| meta.len() != offer.size) {
        return false;
    }
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).is_ok() && hex::encode(hash.finalize()) == offer.sha256
}

#[cfg(test)]
mod tests;
