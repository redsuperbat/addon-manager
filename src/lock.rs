//! addons.lock: which addons the app installed, from where, at which version,
//! and the sha256 of every file. It is the source of truth: `S` (sync) makes
//! the AddOns folder match it again.

use std::{collections::BTreeMap, fs, io, path::Path};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::registry::Source;

/// sha256 of every file in an addon folder, keyed by its path inside the folder.
pub type Files = BTreeMap<String, String>;

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct Lock {
    /// Keyed by package name: the first folder it installed.
    pub packages: BTreeMap<String, Package>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Package {
    pub source: Source,
    pub id: String,
    pub version: String,
    /// Where to download this exact version again. None means it can't be restored.
    pub url: Option<String>,
    pub folders: BTreeMap<String, Files>,
}

impl Lock {
    /// A missing file is an empty lock. A broken one is an error, so we never overwrite it.
    pub fn load(path: &Path) -> io::Result<Lock> {
        match fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Lock::default()),
            Err(e) => Err(e),
        }
    }

    /// Writes a temp file, then renames it, so a crash can't leave half a lock file.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("lock.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(self).map_err(io::Error::other)? + "\n")?;
        fs::rename(tmp, path)
    }

    /// Name of the package that installed `folder`.
    pub fn package_of(&self, folder: &str) -> Option<&String> {
        self.packages.iter().find(|(_, p)| p.folders.contains_key(folder)).map(|(n, _)| n)
    }

    pub fn owner(&self, folder: &str) -> Option<&Package> {
        self.packages.values().find(|p| p.folders.contains_key(folder))
    }

    /// Adds `pkg`, taking its folders away from any package that had them.
    pub fn insert(&mut self, name: String, pkg: Package) {
        for f in pkg.folders.keys() {
            self.remove_folder(f);
        }
        self.packages.insert(name, pkg);
    }

    pub fn remove_folder(&mut self, folder: &str) {
        for p in self.packages.values_mut() {
            p.folders.remove(folder);
        }
        self.packages.retain(|_, p| !p.folders.is_empty());
    }

    pub fn rename_folder(&mut self, from: &str, to: &str) {
        for p in self.packages.values_mut() {
            if let Some(files) = p.folders.remove(from) {
                p.folders.insert(to.to_string(), files);
            }
        }
    }
}

/// Hashes every file under `dir`. Skips .DS_Store, which Finder adds on its own.
pub fn hash_dir(dir: &Path) -> io::Result<Files> {
    let mut out = Files::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d)? {
            let p = e?.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n != ".DS_Store") {
                let rel = p.strip_prefix(dir).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                out.insert(rel, hex(&Sha256::digest(fs::read(&p)?)));
            }
        }
    }
    Ok(out)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// How many files were added, removed or changed between `a` and `b`.
pub fn diff(a: &Files, b: &Files) -> usize {
    a.iter().filter(|(k, v)| b.get(*k) != Some(*v)).count() + b.keys().filter(|k| !a.contains_key(*k)).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_roundtrip() {
        let dir = std::env::temp_dir().join(format!("addon-manager-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Foo/Libs")).unwrap();
        fs::write(dir.join("Foo/Foo.toc"), "## Title: Foo\n").unwrap();
        fs::write(dir.join("Foo/Libs/a.lua"), "x").unwrap();
        fs::write(dir.join("Foo/.DS_Store"), "junk").unwrap();

        let files = hash_dir(&dir.join("Foo")).unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["Foo.toc", "Libs/a.lua"]);
        assert_eq!(files["Libs/a.lua"], "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881");

        let pkg = |folders: &[&str]| Package {
            source: Source::GitHub,
            id: "me/foo".into(),
            version: "v1".into(),
            url: Some("https://example.com/foo.zip".into()),
            folders: folders.iter().map(|f| (f.to_string(), files.clone())).collect(),
        };
        let mut lock = Lock::default();
        lock.insert("Foo".into(), pkg(&["Foo", "Foo_Options"]));
        lock.insert("Bar".into(), pkg(&["Bar", "Foo_Options"]));
        assert_eq!(lock.owner("Foo_Options").unwrap().folders.len(), 2);
        assert_eq!(lock.packages["Foo"].folders.len(), 1);
        lock.remove_folder("Foo");
        assert!(!lock.packages.contains_key("Foo"));
        lock.rename_folder("Bar", "Baz");
        assert!(lock.owner("Baz").is_some());

        let path = dir.join("config/addon-manager/addons.lock"); // save creates the folders
        assert_eq!(Lock::load(&path).unwrap(), Lock::default());
        lock.save(&path).unwrap();
        assert_eq!(Lock::load(&path).unwrap(), lock);
        assert!(fs::read_to_string(&path).unwrap().contains("\"source\": \"github\""));
        fs::write(&path, "{ broken").unwrap();
        assert!(Lock::load(&path).is_err());

        let mut changed = files.clone();
        changed.insert("Libs/a.lua".into(), "other".into());
        changed.insert("new.lua".into(), "x".into());
        changed.remove("Foo.toc");
        assert_eq!(diff(&files, &changed), 3);
        fs::remove_dir_all(&dir).unwrap();
    }
}
