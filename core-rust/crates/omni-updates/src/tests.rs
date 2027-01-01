use super::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

const RELEASE: &[u8] = include_bytes!("../tests-data/release.json");
const RELEASE_SIG: &[u8] = include_bytes!("../tests-data/release.sig");
const OTHER: &[u8] = include_bytes!("../tests-data/other-purpose.json");
const OTHER_SIG: &[u8] = include_bytes!("../tests-data/other-purpose.sig");

/// The file the signed releases name.
fn program() -> Vec<u8> {
    (0..700_000u32).map(|i| ((i * 7) % 251) as u8).collect()
}

/// A server on the loopback: paths and what they give; it knows ranges, and may cut an answer short.
struct Github {
    source: Source,
    asked: Arc<Mutex<Vec<String>>>,
    cut_at: Arc<Mutex<Option<usize>>>,
}

fn github(files: &[(&str, &[u8])]) -> Github {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let files: HashMap<String, Vec<u8>> = files.iter().map(|(path, body)| (format!("/{path}"), body.to_vec())).collect();
    let (asked, cut_at) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(None)));
    let (asked_there, cut_there) = (Arc::clone(&asked), Arc::clone(&cut_at));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok);
            let path = lines.next().unwrap_or_default().split(' ').nth(1).unwrap_or_default().to_string();
            let from: Option<usize> = lines
                .by_ref()
                .take_while(|line| !line.is_empty())
                .find_map(|line| line.strip_prefix("Range: bytes=")?.trim_end_matches('-').parse().ok());
            asked_there.lock().unwrap().push(format!("{path} from {}", from.unwrap_or(0)));
            let Some(body) = files.get(&path) else {
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                continue;
            };
            let rest = &body[from.unwrap_or(0)..];
            let status = if from.is_some() { "206 Partial Content" } else { "200 OK" };
            let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", rest.len());
            let cut = cut_there.lock().unwrap().take().unwrap_or(rest.len());
            let _ = stream.write_all(&rest[..cut]);
        }
    });
    let source = Source::at_a_stand(&base, include_bytes!("../tests-data/key.der").to_vec());
    Github { source, asked, cut_at }
}

fn listing(tags: &[&str]) -> Vec<u8> {
    let releases: Vec<_> = tags
        .iter()
        .map(|tag| serde_json::json!({"tag_name": tag, "draft": false, "prerelease": true,
            "assets": [{"name": "Omni.exe"}, {"name": RELEASE_FILE}, {"name": SIGNATURE_FILE}]}))
        .collect();
    serde_json::to_vec(&releases).unwrap()
}

#[test]
fn versions_are_ordered_as_releases_are() {
    let order = ["0.3.1-alpha", "0.3.2-alpha", "0.3.2-beta", "0.3.2", "0.10.0-alpha", "1.0.0"];
    for pair in order.windows(2) {
        assert!(Version::parse(pair[0]) < Version::parse(pair[1]), "{pair:?}");
    }
    assert_eq!(Version::parse("0.3.1-alpha+eba31a03"), Version::parse("0.3.1-alpha"), "the build's commit says nothing");
    for bad in ["", "1.2", "1.2.3.4", "1.2.x", "+1.2.3", "1.2.3-", "libwebrtc-85a2"] {
        assert_eq!(Version::parse(bad), None, "{bad}");
    }
}

#[test]
fn a_newer_signed_release_is_offered_and_only_a_newer_one() {
    let list = listing(&["libwebrtc-85a2", "v1.2.0-alpha", "v1.1.0-alpha"]);
    let there = github(&[("list", &list), ("v1.2.0-alpha/omni-update.json", RELEASE), ("v1.2.0-alpha/omni-update.json.sig", RELEASE_SIG)]);
    let offer = there.source.check("windows-x64", "1.1.0-alpha+abc", "ru").unwrap().expect("offered");
    assert_eq!((offer.version.as_str(), offer.notes.as_str(), offer.size), ("1.2.0-alpha", "Новое", 700_000));
    let german = there.source.check("windows-x64", "1.1.0-alpha", "de").unwrap().expect("offered");
    assert_eq!(german.notes, "New", "English where there is no such language");
    assert_eq!(there.source.check("windows-x64", "1.2.0-alpha", "ru"), Ok(None), "ours already");
    assert_eq!(there.source.check("windows-x64", "1.2.0", "ru"), Ok(None), "ours is newer");
    assert_eq!(there.source.check("android-arm64", "1.1.0", "ru"), Ok(None), "nothing for this platform");
}

/// Whoever has the GitHub account, and not the release key, can offer nothing: not a file of their own, not
/// something else signed with the key, not an old release under a new number.
#[test]
fn nothing_is_offered_without_the_release_keys_word_for_it() {
    let mut forged = RELEASE.to_vec();
    let at = forged.windows(8).position(|bytes| bytes == b"Omni.exe").unwrap();
    forged[at] = b'X';
    let list = listing(&["v1.2.0-alpha"]);
    for (file, signature, why) in [
        (forged.as_slice(), RELEASE_SIG, "signature"),
        (RELEASE, OTHER_SIG, "signature"),
        (OTHER, OTHER_SIG, "something else"),
    ] {
        let there = github(&[("list", &list), ("v1.2.0-alpha/omni-update.json", file), ("v1.2.0-alpha/omni-update.json.sig", signature)]);
        let refused = there.source.check("windows-x64", "1.0.0", "ru").unwrap_err();
        assert!(refused.contains(why), "{refused}");
    }
    let list = listing(&["v1.3.0", "v1.2.0-alpha"]);
    let old_as_new = [("list", list.as_slice()), ("v1.3.0/omni-update.json", RELEASE), ("v1.3.0/omni-update.json.sig", RELEASE_SIG)];
    let refused = github(&old_as_new).source.check("windows-x64", "1.0.0", "ru").unwrap_err();
    assert!(refused.contains("signed as 1.2.0-alpha"), "{refused}");
    // And a bad one on top does not hide the good one under it.
    let mut both = old_as_new.to_vec();
    both.extend([("v1.2.0-alpha/omni-update.json", RELEASE), ("v1.2.0-alpha/omni-update.json.sig", RELEASE_SIG)]);
    let offer = github(&both).source.check("windows-x64", "1.0.0", "ru").unwrap().expect("offered");
    assert_eq!(offer.version, "1.2.0-alpha");
}

#[test]
fn a_download_goes_on_where_it_broke_and_a_wrong_file_is_thrown_away() {
    let (list, program) = (listing(&["v1.2.0-alpha"]), program());
    let signed = [("list", list.as_slice()), ("v1.2.0-alpha/omni-update.json", RELEASE), ("v1.2.0-alpha/omni-update.json.sig", RELEASE_SIG)];
    let mut files = signed.to_vec();
    files.push(("v1.2.0-alpha/Omni.exe", &program));
    let there = github(&files);
    let offer = there.source.check("windows-x64", "1.0.0", "ru").unwrap().expect("offered");
    let folder = std::env::temp_dir().join(format!("omni-updates-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let to = folder.join("Omni.exe.new");

    *there.cut_at.lock().unwrap() = Some(300_000);
    assert!(there.source.fetch(&offer, &to, &mut |_| true).is_err(), "broke off");
    assert!(!to.exists());
    let have = std::fs::metadata(folder.join("Omni.exe.new.part")).unwrap().len();
    assert!(have > 0 && have <= 300_000, "what came is kept: {have}");
    // Stopped by hand: nothing is lost either.
    assert!(there.source.fetch(&offer, &to, &mut |_| false).is_err());
    let mut seen = Vec::new();
    there.source.fetch(&offer, &to, &mut |bytes| { seen.push(bytes); true }).unwrap();
    assert_eq!(seen.first(), Some(&have), "goes on from there");
    assert_eq!(there.asked.lock().unwrap().last().unwrap(), &format!("/v1.2.0-alpha/Omni.exe from {have}"));
    assert_eq!(std::fs::read(&to).unwrap(), program);
    let requests = there.asked.lock().unwrap().len();
    there.source.fetch(&offer, &to, &mut |_| true).unwrap();
    assert_eq!(there.asked.lock().unwrap().len(), requests, "here already: nothing is asked");

    // Changed on the disk since: not installed, fetched anew.
    std::fs::write(&to, b"something").unwrap();
    assert!(!is_whole(&offer, &to));
    let mut wrong = program.clone();
    wrong[5] ^= 1;
    let mut files = signed.to_vec();
    files.push(("v1.2.0-alpha/Omni.exe", &wrong));
    let there = github(&files);
    let offer = there.source.check("windows-x64", "1.0.0", "ru").unwrap().expect("offered");
    let refused = there.source.fetch(&offer, &folder.join("other"), &mut |_| true).unwrap_err();
    assert!(refused.contains("not the signed one"), "{refused}");
    assert!(!folder.join("other").exists() && !folder.join("other.part").exists());
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The key built in is the one the published Android package is signed with.
#[test]
fn the_release_key_is_an_rsa_4096_key() {
    assert_eq!(RELEASE_KEY.len(), 526);
    assert_eq!(&RELEASE_KEY[..4], &[0x30, 0x82, 0x02, 0x0a]);
}
