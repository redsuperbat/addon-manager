//! Searching and downloading from GitHub, WoWInterface and CurseForge, through curl.

use std::{
    env, fs,
    io::{self, Write},
    path::Path,
    process::{Command, Stdio},
    thread,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    GitHub,
    WoWInterface,
    CurseForge,
    /// Installed from a zip file with `i`.
    Zip,
    /// Was already in the AddOns folder, tracked with `t`.
    Local,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::GitHub => "GitHub",
            Source::WoWInterface => "WoWInterface",
            Source::CurseForge => "CurseForge",
            Source::Zip => "zip file",
            Source::Local => "local",
        }
    }
}

/// README or description text.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Doc {
    #[default]
    None,
    Markdown(String),
    Plain(String),
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub source: Source,
    pub id: String,
    pub name: String,
    pub author: String,
    /// Latest version: file SHA-1 for CurseForge, else the author's version text.
    /// GitHub shows the last update date here; its commit hash comes from `resolve`.
    pub version: String,
    pub desc: String,
    /// Stars on GitHub, downloads elsewhere.
    pub popularity: u64,
    /// Known download link (CurseForge only).
    pub url: Option<String>,
}

const PER_SOURCE: usize = 15;
/// CurseForge's game version type for the Forever client (game version 1.60.x).
const CF_FOREVER: u64 = 88568;
const WOWI_LIST: &str = "https://api.mmoui.com/v3/game/WOW/filelist.json";
const GH_JSON: &str = "Accept: application/vnd.github+json";

/// Searches all registries at once. Returns the hits and one error line per failed registry.
pub fn search(q: &str) -> (Vec<Hit>, Vec<String>) {
    type Search = fn(&str) -> io::Result<Vec<Hit>>;
    let jobs: [(Source, Search); 3] = [
        (Source::GitHub, search_github),
        (Source::WoWInterface, search_wowi),
        (Source::CurseForge, search_curseforge),
    ];
    thread::scope(|s| {
        let running: Vec<_> = jobs.iter().map(|&(src, f)| (src, s.spawn(move || f(q)))).collect();
        let (mut hits, mut errs) = (vec![], vec![]);
        for (src, job) in running {
            match job.join().unwrap_or_else(|_| Err(io::Error::other("crashed"))) {
                Ok(h) => hits.extend(h),
                Err(e) => errs.push(format!("{}: {e}", src.label())),
            }
        }
        // Grouped by registry, most stars (GitHub) or downloads (others) first.
        // Stars and downloads aren't comparable, so the groups aren't mixed.
        hits.sort_by_key(|h| (jobs.iter().position(|j| j.0 == h.source), std::cmp::Reverse(h.popularity)));
        (hits, errs)
    })
}

/// Download link and version for a hit. GitHub uses the latest release zip, else the newest commit.
pub fn resolve(h: &Hit) -> io::Result<(String, String)> {
    let (url, version) = match h.source {
        Source::GitHub => {
            let base = format!("https://api.github.com/repos/{}", h.id);
            let release = get_json(&format!("{base}/releases/latest"), &[], GH_JSON, github_token()).ok();
            let assets = release.as_ref().and_then(|r| r["assets"].as_array()).into_iter().flatten();
            let zips: Vec<&Value> = assets.filter(|a| s(&a["name"]).to_lowercase().ends_with(".zip")).collect();
            // ponytail: "forever" in the name, else the first zip. Pick by flavor if repos ship many.
            let pick = zips.iter().find(|a| s(&a["name"]).to_lowercase().contains("forever")).or(zips.first());
            // The version is always the full commit hash: the release tag's commit, else the newest one.
            let (asset, git_ref) = match (pick, &release) {
                (Some(a), Some(r)) => (Some(s(&a["browser_download_url"])), s(&r["tag_name"])),
                _ => (None, "HEAD".to_string()),
            };
            let git_ref: String = git_ref
                .bytes()
                .map(|b| if b.is_ascii_alphanumeric() || b"-._".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
                .collect();
            let sha = curl(&format!("{base}/commits/{git_ref}"), &[], "Accept: application/vnd.github.sha", github_token(), None)?;
            let sha = String::from_utf8_lossy(&sha).trim().to_string();
            if sha.len() != 40 {
                return Err(io::Error::other("couldn't read the commit hash"));
            }
            (asset.unwrap_or_else(|| format!("https://github.com/{}/archive/{sha}.zip", h.id)), sha)
        }
        Source::WoWInterface => {
            let v = wowi_details(&h.id)?;
            (s(&v[0]["UIDownload"]), s(&v[0]["UIVersion"]))
        }
        Source::CurseForge => {
            // Search hits carry their newest file; locked packages look theirs up.
            let h = if h.url.is_some() { h.clone() } else { curseforge_mod(&h.id)? };
            match h.url {
                Some(u) => (u, h.version),
                None => return Err(io::Error::other(format!("{}'s author only allows downloads in the CurseForge app", h.name))),
            }
        }
        Source::Zip | Source::Local => return Err(io::Error::other("not from a registry")),
    };
    if url.is_empty() {
        return Err(io::Error::other("no download link"));
    }
    Ok((url, version))
}

/// A 40-character hex string: a git commit hash or a file SHA-1.
pub fn is_sha(v: &str) -> bool {
    v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Downloads `url` to `dest`. With `sha1`, fails unless the file has exactly that hash.
/// The addon's README (GitHub) or description (WoWInterface, CurseForge).
pub fn readme(h: &Hit) -> io::Result<Doc> {
    match h.source {
        Source::GitHub => {
            // raw.githubusercontent.com doesn't count against the API rate limit.
            let raw = curl(&format!("https://raw.githubusercontent.com/{}/HEAD/README.md", h.id), &[], "", None, None)
                .or_else(|_| {
                    let api = format!("https://api.github.com/repos/{}/readme", h.id);
                    curl(&api, &[], "Accept: application/vnd.github.raw", github_token(), None)
                })?;
            Ok(Doc::Markdown(String::from_utf8_lossy(&raw).into_owned()))
        }
        Source::WoWInterface => Ok(Doc::Plain(plain(&s(&wowi_details(&h.id)?[0]["UIDescription"]), true))),
        Source::CurseForge => {
            let url = format!("https://api.curseforge.com/v1/mods/{}/description", h.id);
            let v = get_json(&url, &[], "Accept: application/json", Some(curseforge_key()?))?;
            Ok(Doc::Plain(plain(&s(&v["data"]), false)))
        }
        Source::Zip | Source::Local => Err(io::Error::other("not from a registry")),
    }
}

/// Markdown, HTML or BBCode as readable text: tags and image lines go, entities are decoded.
pub fn plain(text: &str, bbcode: bool) -> String {
    let mut t = text.replace('\r', "");
    for (from, to) in [("<br", "\n<br"), ("</p>", "\n\n"), ("<li>", "• "), ("</li>", "\n"), ("</h", "\n</h"), ("</div>", "\n")] {
        t = t.replace(from, to);
    }
    t = strip_tags(&t, '<', '>');
    if bbcode {
        t = strip_tags(&t.replace("[*]", "• "), '[', ']');
    }
    for (from, to) in [("&nbsp;", " "), ("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#39;", "'"), ("&amp;", "&")] {
        t = t.replace(from, to);
    }
    let mut out = String::new();
    let mut blanks = 0;
    for line in t.lines().map(str::trim_end) {
        let start = line.trim_start();
        let lower = start.to_lowercase();
        let image_link = lower.starts_with("http") && [".png", ".jpg", ".jpeg", ".gif"].iter().any(|e| lower.ends_with(e));
        if start.starts_with("![") || start.starts_with("[![") || image_link {
            continue; // images and badges
        }
        blanks = if start.is_empty() { blanks + 1 } else { 0 };
        if blanks < 2 {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

/// Removes tags like <b>, </p> or [url=x]: `open`, then a letter, / or !, up to `close`.
pub fn strip_tags(text: &str, open: char, close: char) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find(open) {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 1..];
        let is_tag = tail.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!');
        match tail.find(close) {
            Some(j) if is_tag => rest = &tail[j + 1..],
            _ => {
                out.push(open);
                rest = tail;
            }
        }
    }
    out + rest
}

/// The addon's web page, built from its ID. (CurseForge redirects /projects/<id> to the page.)
pub fn page_url(source: Source, id: &str) -> Option<String> {
    match source {
        Source::GitHub => Some(format!("https://github.com/{id}")),
        Source::WoWInterface => Some(format!("https://www.wowinterface.com/downloads/info{id}.html")),
        Source::CurseForge => Some(format!("https://www.curseforge.com/projects/{id}")),
        Source::Zip | Source::Local => None,
    }
}

pub fn download(url: &str, dest: &Path, sha1: Option<&str>) -> io::Result<()> {
    curl(url, &[], "", None, Some(dest))?;
    if let Some(want) = sha1 {
        let got = crate::lock::hex(&Sha1::digest(fs::read(dest)?));
        if !got.eq_ignore_ascii_case(want) {
            return Err(io::Error::other(format!("download doesn't match its SHA-1 (expected {want}, got {got})")));
        }
    }
    Ok(())
}

fn search_github(q: &str) -> io::Result<Vec<Hit>> {
    // Forks are hidden by default, and most Forever addons are forks.
    let params = [("q", format!("{q} fork:true")), ("per_page", PER_SOURCE.to_string())];
    let v = get_json("https://api.github.com/search/repositories", &params, GH_JSON, github_token()).map_err(|e| {
        let hint = if github_token().is_none() { " (rate limited? set GITHUB_TOKEN)" } else { "" };
        io::Error::other(format!("{e}{hint}"))
    })?;
    Ok(github_hits(&v))
}

fn search_wowi(q: &str) -> io::Result<Vec<Hit>> {
    // ponytail: downloads the whole 6 MB list per search; cache it if searching feels slow.
    Ok(wowi_hits(&get_json(WOWI_LIST, &[], "", None)?, q))
}

fn wowi_details(id: &str) -> io::Result<Value> {
    get_json(&format!("https://api.mmoui.com/v3/game/WOW/filedetails/{id}.json"), &[], "", None)
}

const CURSEFORGE_KEY_FILE: &str = ".secrets/curseforge-api-key";

/// The CurseForge API key header (sent through stdin by `curl`).
/// From CURSEFORGE_API_KEY, else ~/.secrets/curseforge-api-key.
fn curseforge_key() -> io::Result<String> {
    let key = env::var("CURSEFORGE_API_KEY")
        .ok()
        .or_else(|| fs::read_to_string(crate::home().join(CURSEFORGE_KEY_FILE)).ok())
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .ok_or_else(|| io::Error::other(format!("skipped, no API key in ~/{CURSEFORGE_KEY_FILE} (free at console.curseforge.com)")))?;
    Ok(format!("x-api-key: {key}"))
}

fn search_curseforge(q: &str) -> io::Result<Vec<Hit>> {
    let key = curseforge_key()?;
    let params = [
        ("gameId", "1".to_string()),
        ("searchFilter", q.to_string()),
        ("pageSize", PER_SOURCE.to_string()),
        ("sortField", "2".to_string()), // popularity
        ("sortOrder", "desc".to_string()),
    ];
    let v = get_json("https://api.curseforge.com/v1/mods/search", &params, "Accept: application/json", Some(key)).map_err(|e| {
        let hint = if e.to_string().contains("403") { " (API key rejected: use the key from console.curseforge.com)" } else { "" };
        io::Error::other(format!("{e}{hint}"))
    })?;
    Ok(curseforge_hits(&v))
}

fn github_hits(v: &Value) -> Vec<Hit> {
    let items = v["items"].as_array().into_iter().flatten();
    items
        .map(|r| Hit {
            source: Source::GitHub,
            id: s(&r["full_name"]),
            name: s(&r["name"]),
            author: s(&r["owner"]["login"]),
            version: s(&r["pushed_at"]).chars().take(10).collect(),
            desc: s(&r["description"]),
            popularity: r["stargazers_count"].as_u64().unwrap_or(0),
            url: None,
        })
        .collect()
}

/// Every word in `q` must be in the name.
fn wowi_hits(v: &Value, q: &str) -> Vec<Hit> {
    let q = q.to_lowercase();
    let mut hits: Vec<Hit> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| {
            let name = s(&a["UIName"]).to_lowercase();
            q.split_whitespace().all(|w| name.contains(w))
        })
        .map(|a| Hit {
            source: Source::WoWInterface,
            id: s(&a["UID"]),
            name: s(&a["UIName"]),
            author: s(&a["UIAuthorName"]),
            version: s(&a["UIVersion"]),
            desc: a["UICompatibility"].as_array().into_iter().flatten().map(|c| s(&c["name"])).collect::<Vec<_>>().join(", "),
            popularity: s(&a["UIDownloadTotal"]).parse().unwrap_or(0),
            url: None,
        })
        .collect();
    hits.sort_by_key(|h| std::cmp::Reverse(h.popularity));
    hits.truncate(PER_SOURCE);
    hits
}

fn curseforge_mod(id: &str) -> io::Result<Hit> {
    let url = format!("https://api.curseforge.com/v1/mods/{id}");
    Ok(curseforge_hit(&get_json(&url, &[], "Accept: application/json", Some(curseforge_key()?))?["data"]))
}

fn curseforge_hits(v: &Value) -> Vec<Hit> {
    v["data"].as_array().into_iter().flatten().map(curseforge_hit).collect()
}

fn curseforge_hit(m: &Value) -> Hit {
    let files = m["latestFiles"].as_array().map(Vec::as_slice).unwrap_or_default();
    // Prefer the newest build for the Forever client (releases before betas), else the main file.
    // ponytail: assumes CurseForge lists that build in latestFiles; fetch it by ID if one is ever missing.
    let indexes = m["latestFilesIndexes"].as_array().map(Vec::as_slice).unwrap_or_default();
    let forever = indexes
        .iter()
        .filter(|i| i["gameVersionTypeId"] == CF_FOREVER)
        .min_by_key(|i| i["releaseType"].as_u64().unwrap_or(u64::MAX))
        .and_then(|i| files.iter().find(|f| f["id"] == i["fileId"]));
    let file = forever.or_else(|| files.iter().find(|f| f["id"] == m["mainFileId"])).or(files.first());
    // hashes: [{"value": "...", "algo": 1}], where algo 1 is SHA-1 and 2 is MD5.
    let sha1 = file.and_then(|f| f["hashes"].as_array()?.iter().find(|h| h["algo"] == 1).map(|h| s(&h["value"])));
    Hit {
        source: Source::CurseForge,
        id: s(&m["id"]),
        name: s(&m["name"]),
        author: s(&m["authors"][0]["name"]),
        version: sha1.filter(|h| is_sha(h)).or(file.map(|f| s(&f["displayName"]))).unwrap_or_default(),
        desc: s(&m["summary"]),
        popularity: m["downloadCount"].as_f64().unwrap_or(0.0) as u64,
        url: file.and_then(|f| f["downloadUrl"].as_str()).map(String::from),
    }
}

/// A JSON string or number as text, else "".
fn s(v: &Value) -> String {
    match v {
        Value::String(x) => x.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn github_token() -> Option<String> {
    env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty()).map(|t| format!("Authorization: Bearer {t}"))
}

fn get_json(url: &str, params: &[(&str, String)], accept: &str, secret: Option<String>) -> io::Result<Value> {
    serde_json::from_slice(&curl(url, params, accept, secret, None)?).map_err(io::Error::other)
}

/// Runs curl and returns the body (or writes it to `out`). The `secret` header
/// goes through stdin, so tokens don't show up in the process list.
fn curl(url: &str, params: &[(&str, String)], header: &str, secret: Option<String>, out: Option<&Path>) -> io::Result<Vec<u8>> {
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--connect-timeout", "15", "-A", "addon-manager"]);
    if !params.is_empty() {
        cmd.arg("-G");
    }
    for (k, v) in params {
        cmd.arg("--data-urlencode").arg(format!("{k}={v}"));
    }
    if !header.is_empty() {
        cmd.args(["-H", header]);
    }
    if secret.is_some() {
        cmd.args(["-H", "@-"]);
    }
    match out {
        Some(p) => _ = cmd.arg("-o").arg(p),
        None => _ = cmd.args(["--max-time", "30"]), // API calls; downloads may take longer
    }
    let mut child = cmd.arg(url).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    child.stdin.take().expect("piped").write_all(secret.unwrap_or_default().as_bytes())?;
    let o = child.wait_with_output()?;
    if o.status.success() {
        return Ok(o.stdout);
    }
    let err = String::from_utf8_lossy(&o.stderr);
    Err(io::Error::other(err.trim().trim_start_matches("curl: ").to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_hits() {
        let gh = json!({"items": [{"full_name": "Questie/Questie", "name": "Questie", "owner": {"login": "Questie"},
            "pushed_at": "2026-11-30T10:00:00Z", "description": "Quest helper", "stargazers_count": 1234}]});
        let h = &github_hits(&gh)[0];
        assert_eq!((h.id.as_str(), h.version.as_str(), h.popularity), ("Questie/Questie", "2026-11-30", 1234));

        let wowi = json!([
            {"UID": "1", "UIName": "Questie", "UIDownloadTotal": "10", "UICompatibility": [{"name": "Classic"}]},
            {"UID": "2", "UIName": "Questie Forever Edition", "UIDownloadTotal": "99", "UICompatibility": null},
            {"UID": "3", "UIName": "Bagnon", "UIDownloadTotal": "5000"}
        ]);
        let hits = wowi_hits(&wowi, "questie");
        assert_eq!(hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), ["2", "1"]);
        assert_eq!(hits[1].desc, "Classic");
        assert_eq!(wowi_hits(&wowi, "forever QUESTIE").len(), 1);

        let cf = json!({"data": [
            {"id": 334372, "name": "Questie", "summary": "Quests", "downloadCount": 1.5e7, "authors": [{"name": "Aero"}],
             "mainFileId": 7, "latestFiles": [
                {"id": 6, "displayName": "old", "downloadUrl": "https://x/old.zip"},
                {"id": 7, "displayName": "v12", "downloadUrl": "https://x/v12.zip",
                 "hashes": [{"value": "d41d8cd98f00b204e9800998ecf8427e", "algo": 2},
                            {"value": "A94A8FE5CCB19BA61C4C0873D391E987982FBBD3", "algo": 1}]}]},
            {"id": 5, "name": "NoDist", "mainFileId": 1, "latestFiles": [{"id": 1, "displayName": "v1", "downloadUrl": null}]},
            {"id": 6, "name": "HasForever", "mainFileId": 1, "latestFiles": [
                {"id": 1, "displayName": "Mists", "downloadUrl": "https://x/mists.zip"},
                {"id": 2, "displayName": "Forever beta", "downloadUrl": "https://x/beta.zip"},
                {"id": 3, "displayName": "Forever", "downloadUrl": "https://x/forever.zip"}],
             "latestFilesIndexes": [
                {"fileId": 1, "gameVersionTypeId": 79434, "releaseType": 1},
                {"fileId": 2, "gameVersionTypeId": 88568, "releaseType": 2},
                {"fileId": 3, "gameVersionTypeId": 88568, "releaseType": 1}]}
        ]});
        let hits = curseforge_hits(&cf);
        let sha1 = "A94A8FE5CCB19BA61C4C0873D391E987982FBBD3";
        assert_eq!((hits[0].id.as_str(), hits[0].version.as_str(), hits[0].popularity), ("334372", sha1, 15_000_000));
        assert_eq!(hits[1].version, "v1", "no hash: falls back to the display name");
        assert_eq!(hits[0].url.as_deref(), Some("https://x/v12.zip"));
        assert_eq!(hits[1].url, None);
        assert_eq!(hits[2].url.as_deref(), Some("https://x/forever.zip"), "the Forever release wins over main and beta");
        assert!(resolve(&hits[1]).is_err());
        assert_eq!(resolve(&hits[0]).unwrap(), ("https://x/v12.zip".into(), sha1.into()));
    }

    #[test]
    fn plain_text() {
        let md = "![logo](x.png)\r\n[![badge](b)](c)\n# Title <img src=\"a\">\n\n\n\nUse a < b &amp; [link](u).\n";
        assert_eq!(plain(md, false), "# Title\n\nUse a < b & [link](u).");
        let html = "<h2>Hi</h2><p>One<br/>two</p><ul><li>a</li><li>b</li></ul>";
        assert_eq!(plain(html, false), "Hi\nOne\ntwo\n\n• a\n• b");
        let bb = "[SIZE=\"3\"][b]News[/b]:[/SIZE]\r\n[list][*]Fixed [url=http://x]this[/url][/list] [1]\n[IMG]http://x/a.PNG[/IMG]";
        assert_eq!(plain(bb, true), "News:\n• Fixed this [1]");
    }

    #[test]
    fn download_checks_sha1() {
        let dir = env::temp_dir().join(format!("addon-manager-dl-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (src, dest) = (dir.join("src.zip"), dir.join("dest.zip"));
        fs::write(&src, "test").unwrap();
        let url = format!("file://{}", src.display());
        // SHA-1 of "test", in either case.
        assert!(download(&url, &dest, Some("a94a8fe5ccb19ba61c4c0873d391e987982fbbd3")).is_ok());
        assert!(download(&url, &dest, Some("A94A8FE5CCB19BA61C4C0873D391E987982FBBD3")).is_ok());
        let err = download(&url, &dest, Some("0000000000000000000000000000000000000000")).unwrap_err();
        assert!(err.to_string().contains("doesn't match"));
        assert!(download(&url, &dest, None).is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }
}
