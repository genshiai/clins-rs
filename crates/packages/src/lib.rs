// SPDX-License-Identifier: Apache-2.0
//! Offline, checksum-pinned FHIR package ingestion. No archive extraction or HTTP.
//!
//! The lock pins what is in a package, not the archive around it. When a publisher rebuilds a
//! version, order and times in the archive change even if every definition stays the same.
use anyhow::{Context, Result, bail, ensure};
use flate2::read::MultiGzDecoder;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    io::Read,
    path::Path,
};

pub use clins_core::Package;

/// The package's label. It carries the build time, so its bytes are not pinned; the fields the
/// validator relies on are compared with the lock instead ([`Lock::check_manifest`]).
const MANIFEST: &str = "package/package.json";
const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    packages: Vec<Package>,
    #[serde(default)]
    fixtures: Vec<Asset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    file: String,
    sha256: String,
    source: String,
}

impl Lock {
    fn read(path: &Path) -> Result<Self> {
        let lock: Self = serde_json::from_reader(std::fs::File::open(path)?)
            .with_context(|| format!("invalid package lock {}", path.display()))?;
        let mut names = HashSet::new();
        for p in &lock.packages {
            ensure!(names.insert(&p.name), "duplicate package: {}", p.name);
        }
        let packages = lock.packages.iter().map(|p| &p.contents_sha256);
        for digest in packages.chain(lock.fixtures.iter().map(|f| &f.sha256)) {
            ensure!(
                digest.len() == 64 && hex::decode(digest).is_ok(),
                "invalid checksum: {digest}"
            );
        }
        Ok(lock)
    }

    /// The files of a package by path, once its label and contents match the lock. `prepare` and
    /// `load` both read archives only through here, so neither accepts what the other refuses.
    fn open(&self, package: &Package, archive: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut files = read_archive(archive)?;
        let manifest = files
            .remove(MANIFEST)
            .with_context(|| format!("missing {MANIFEST}"))?;
        let manifest: Value =
            serde_json::from_slice(&manifest).with_context(|| format!("invalid {MANIFEST}"))?;
        self.check_manifest(package, &manifest)?;
        let actual = contents_sha256(&files);
        ensure!(
            actual == package.contents_sha256,
            "contents differ from the lock: expected contents_sha256 {}, got {actual}",
            package.contents_sha256
        );
        Ok(files)
    }

    /// No checksum covers the manifest, so a field of an unexpected shape is refused, not skipped.
    fn check_manifest(&self, package: &Package, manifest: &Value) -> Result<()> {
        ensure!(
            manifest["name"] == package.name && manifest["version"] == package.version,
            "package identity mismatch: got {} {}",
            manifest["name"],
            manifest["version"]
        );
        let versions = manifest
            .get("fhirVersions")
            .or_else(|| manifest.get("fhir-version-list"))
            .unwrap_or(&Value::Null);
        ensure!(
            versions
                .as_array()
                .is_some_and(|v| v.iter().all(|v| v == "4.0.1") && !v.is_empty()),
            "package must target R4 4.0.1, got {versions}"
        );
        match &manifest["dependencies"] {
            Value::Null => {}
            Value::Object(dependencies) => {
                for (name, version) in dependencies {
                    let locked = self.version_of(name);
                    ensure!(
                        locked.is_some_and(|locked| version == locked),
                        "missing or incompatible dependency: {name} {version}, the lock has {}",
                        locked.unwrap_or("none")
                    );
                }
            }
            other => bail!("invalid dependencies in {MANIFEST}: {other}"),
        }
        Ok(())
    }

    fn version_of(&self, name: &str) -> Option<&str> {
        let listed = self.packages.iter().find(|p| p.name == name);
        // Every package targets R4 (checked above), so a lock need not list the core package.
        listed
            .map(|p| p.version.as_str())
            .or_else(|| (name == "hl7.fhir.r4.core").then_some("4.0.1"))
    }
}

/// Identifies files by path and content, whatever archive they came in: one line per file as
/// `shasum -a 256` prints it, in byte order of the paths, hashed once more.
fn contents_sha256(files: &BTreeMap<String, Vec<u8>>) -> String {
    let mut lines = Sha256::new();
    for (path, data) in files {
        lines.update(format!("{}  {path}\n", hex::encode(Sha256::digest(data))));
    }
    hex::encode(lines.finalize())
}

/// Reads every file into memory; nothing is extracted. Refuses whatever would leave open which
/// files `contents_sha256` stands for: links, repeated paths and ambiguous names.
fn read_archive(archive: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    ensure!(archive.len() <= MAX_FILE_BYTES, "package too large");
    // All members of the stream, as `tar xzf` would read it.
    let mut archive = tar::Archive::new(MultiGzDecoder::new(archive).take(512 * 1024 * 1024));
    let mut files = BTreeMap::new();
    for (index, entry) in archive.entries()?.enumerate() {
        ensure!(index < 20000, "too many archive entries");
        let mut entry = entry.context("unreadable archive")?;
        let path = entry_path(&entry.path_bytes())?;
        let kind = entry.header().entry_type();
        if kind.is_dir() || kind.is_pax_global_extensions() {
            continue;
        }
        ensure!(kind.is_file(), "not a regular file: {path}");
        ensure!(
            entry.size() <= MAX_FILE_BYTES as u64,
            "archive entry too large: {path}"
        );
        let mut data = Vec::new();
        entry
            .read_to_end(&mut data)
            .with_context(|| format!("unreadable archive entry: {path}"))?;
        ensure!(!files.contains_key(&path), "duplicate archive path: {path}");
        files.insert(path, data);
    }
    Ok(files)
}

/// Where the entry would be extracted to: `./a//b` and `a/b` are the same file.
fn entry_path(raw: &[u8]) -> Result<String> {
    let raw = std::str::from_utf8(raw).context("archive path is not UTF-8")?;
    // A line break could make different files give the same lines in `contents_sha256`. `shasum`
    // escapes all three characters, so the value computed by hand would no longer be the same.
    ensure!(
        !raw.contains(['\n', '\r', '\\'])
            && !raw.starts_with('/')
            && raw.split('/').all(|part| part != ".."),
        "unsafe archive path: {raw:?}"
    );
    let parts = raw.split('/').filter(|part| !matches!(*part, "" | "."));
    Ok(parts.collect::<Vec<_>>().join("/"))
}

/// Operator-invoked preparation only. Validation itself never performs HTTP.
pub fn prepare(path: &Path) -> Result<()> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(90))
        .build()?;
    prepare_from(path, |source| download(&client, source))
}

fn prepare_from(path: &Path, download: impl Fn(&str) -> Result<Vec<u8>>) -> Result<()> {
    let lock = Lock::read(path)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    for p in &lock.packages {
        let check = |data: &[u8]| lock.open(p, data).map(drop);
        fetch(&dir.join(&p.file), &p.source, &download, check)
            .with_context(|| format!("{} {}", p.name, p.version))?;
    }
    for asset in &lock.fixtures {
        let check = |data: &[u8]| {
            let actual = hex::encode(Sha256::digest(data));
            ensure!(
                actual == asset.sha256,
                "file differs from the lock: expected sha256 {}, got {actual}",
                asset.sha256
            );
            Ok(())
        };
        fetch(&dir.join(&asset.file), &asset.source, &download, check)?;
    }
    Ok(())
}

/// Checks a file that is already there, or downloads it and keeps it only if it passes.
fn fetch(
    target: &Path,
    source: &str,
    download: impl Fn(&str) -> Result<Vec<u8>>,
    check: impl Fn(&[u8]) -> Result<()>,
) -> Result<()> {
    if target.exists() {
        return std::fs::read(target)
            .map_err(Into::into)
            .and_then(|data| check(&data))
            .with_context(|| format!("existing file {}", target.display()));
    }
    let data = download(source)
        .and_then(|data| check(&data).map(|()| data))
        .with_context(|| format!("download {source}"))?;
    std::fs::create_dir_all(target.parent().context("missing parent")?)?;
    use std::io::Write;
    // create_new protects pre-existing files, even when another preparer races us.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    file.write_all(&data)?;
    Ok(())
}

fn download(client: &reqwest::blocking::Client, source: &str) -> Result<Vec<u8>> {
    ensure!(
        source.starts_with("https://"),
        "package sources must use HTTPS"
    );
    let response = client.get(source).send()?.error_for_status()?;
    ensure!(
        response.url().scheme() == "https",
        "insecure download redirect"
    );
    let mut data = Vec::new();
    response
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= MAX_FILE_BYTES, "asset too large");
    Ok(data)
}

/// Resources come in the order of the lock, then of their paths; never in the archive's order.
pub fn load(path: &Path) -> Result<(Vec<Package>, Vec<Value>)> {
    let lock = Lock::read(path)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut resources = Vec::new();
    for p in &lock.packages {
        let file = dir.join(&p.file);
        let files = std::fs::read(&file)
            .map_err(Into::into)
            .and_then(|archive| lock.open(p, &archive))
            .with_context(|| format!("{} {}: {}", p.name, p.version, file.display()))?;
        for (name, data) in files {
            if Path::new(&name).extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            let mut resource: Value = serde_json::from_slice(&data)
                .with_context(|| format!("invalid JSON in {}: {name}", p.name))?;
            if resource.get("resourceType").is_none() {
                continue;
            }
            if resource["resourceType"] == "StructureDefinition"
                && resource.get("version").is_none()
            {
                resource["version"] = Value::String(p.version.clone());
            }
            resources.push(resource);
        }
    }
    Ok((lock.packages, resources))
}

/// Build a validator from a verified, operator-selected local package lock.
pub fn from_lock(path: &Path) -> Result<clins_core::Service> {
    let (packages, resources) = load(path)?;
    clins_core::Service::from_resources(resources, packages)
}

pub fn from_definitions(paths: &[impl AsRef<Path>]) -> Result<clins_core::Service> {
    let mut resources = Vec::new();
    for path in paths {
        let bytes = std::fs::read(path)?;
        ensure!(
            bytes.len() <= clins_core::MAX_INPUT_BYTES,
            "definition too large"
        );
        resources.push(serde_json::from_slice(&bytes)?);
    }
    clins_core::Service::from_resources(resources, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use serde_json::json;
    use std::{io::Write, path::PathBuf};
    use tar::EntryType;

    /// What the command in README.md prints for `package()`; computed with it, not with this module.
    const FILES_SHA256: &str = "d69aefcca11517ef8b81b10168e2b3d5b549eef807d1259f1082b98ba0935810";

    type Entry = (EntryType, Vec<u8>, Vec<u8>);

    fn entry(kind: EntryType, path: impl AsRef<[u8]>, data: impl AsRef<[u8]>) -> Entry {
        (kind, path.as_ref().to_vec(), data.as_ref().to_vec())
    }

    fn file(path: impl AsRef<[u8]>, data: impl AsRef<[u8]>) -> Entry {
        entry(EntryType::Regular, path, data)
    }

    fn manifest(field: &str, value: Value) -> Entry {
        let mut manifest = json!({"name":"test-package","version":"1.0.0","fhirVersions":["4.0.1"],"dependencies":{"hl7.fhir.r4.core":"4.0.1"},"description":"built at 2026-01-01T00:00UTC"});
        manifest[field] = value;
        file(MANIFEST, manifest.to_string())
    }

    fn package() -> Vec<Entry> {
        let resource = |kind, url| json!({"resourceType":kind,"url":url}).to_string();
        vec![
            manifest("version", json!("1.0.0")),
            file("LICENSE", "not read"),
            file("package/CodeSystem-b.json", resource("CodeSystem", "b")),
            file(
                "package/StructureDefinition-a.json",
                resource("StructureDefinition", "a"),
            ),
            // Not the manifest, in spite of its name.
            file("package/other/package.json", resource("ValueSet", "c")),
        ]
    }

    /// Writes the paths as given, including ones that the `tar` crate would refuse to write.
    fn tar(mtime: u64, entries: &[Entry]) -> Vec<u8> {
        let mut archive = tar::Builder::new(Vec::new());
        for (kind, path, data) in entries {
            let mut header = tar::Header::new_ustar();
            header.as_old_mut().name[..path.len()].copy_from_slice(path);
            header.set_entry_type(*kind);
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(mtime);
            header.set_cksum();
            archive.append(&header, data.as_slice()).unwrap();
        }
        archive.into_inner().unwrap()
    }

    fn gzip(level: Compression, data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), level);
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn package_with(change: impl FnOnce(&mut Vec<Entry>)) -> Vec<u8> {
        let mut entries = package();
        change(&mut entries);
        gzip(Compression::default(), &tar(0, &entries))
    }

    /// An archive next to a lock for `package()`. Nothing listens at the source, so any attempt to
    /// download fails at once.
    fn fixture(archive: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("package.tgz");
        std::fs::write(&file, archive).unwrap();
        let lock = dir.path().join("lock.json");
        std::fs::write(&lock, json!({"packages":[{"name":"test-package","version":"1.0.0","file":"package.tgz","source":"https://127.0.0.1:1/package.tgz","contents_sha256":FILES_SHA256}]}).to_string()).unwrap();
        (dir, lock, file)
    }

    /// Both `prepare` and `load` refuse the archive, name it, and give the same reason.
    fn refuses(reason: &str, archive: &[u8]) {
        let (_dir, lock, file) = fixture(archive);
        let name = file.display();
        let prepare = format!("{:#}", prepare(&lock).unwrap_err());
        let load = format!("{:#}", load(&lock).unwrap_err());
        let prepare = prepare.strip_prefix(&format!("test-package 1.0.0: existing file {name}: "));
        let load = load.strip_prefix(&format!("test-package 1.0.0: {name}: "));
        assert_eq!(prepare, load);
        assert!(load.unwrap().contains(reason), "{load:?}, not {reason}");
        assert_eq!(std::fs::read(&file).unwrap(), archive);
    }

    #[test]
    fn a_repack_passes_and_loads_the_same_resources_in_the_same_order() {
        let original = package_with(|_| ());
        let same = tar(0, &package());
        let level = Compression::default();
        // As `tar czf package.tgz .` or `git archive` would write it.
        let from_a_folder = package_with(|p| {
            p.iter_mut().for_each(|(_, path, _)| {
                path.splice(..0, *b"./");
            });
            p.insert(0, entry(EntryType::Directory, "./package/", ""));
            p.insert(0, entry(EntryType::Directory, "./", ""));
            p.insert(0, entry(EntryType::XGlobalHeader, "pax_global_header", ""));
        });
        let repacked = [
            package_with(|p| p.reverse()),
            package_with(|p| p[0] = manifest("description", json!("built later"))),
            gzip(level, &tar(1_800_000_000, &package())),
            gzip(Compression::none(), &same),
            same.chunks(700)
                .flat_map(|part| gzip(level, part))
                .collect(),
            from_a_folder,
        ];
        for (index, archive) in repacked.iter().chain([&original]).enumerate() {
            assert_eq!(archive == &original, index == repacked.len());
            let (_dir, lock, file) = fixture(archive);
            prepare(&lock).unwrap();
            assert_eq!(&std::fs::read(&file).unwrap(), archive);
            let (packages, resources) = load(&lock).unwrap();
            assert_eq!(packages[0].contents_sha256, FILES_SHA256);
            assert_eq!(
                resources,
                [
                    json!({"resourceType":"CodeSystem","url":"b"}),
                    json!({"resourceType":"StructureDefinition","url":"a","version":"1.0.0"}),
                    json!({"resourceType":"ValueSet","url":"c"}),
                ]
            );
        }
    }

    #[test]
    fn changed_contents_stop_until_the_value_in_the_error_is_put_in_the_lock() {
        for archive in [
            package_with(|p| p[1].2[0] ^= 1),
            package_with(|p| p[3].2 = p[3].2.to_ascii_uppercase()),
            package_with(|p| p[3].1 = b"package/StructureDefinition-b.json".to_vec()),
            package_with(|p| p.push(file("package/ValueSet-d.json", "{}"))),
            package_with(|p| drop(p.pop())),
        ] {
            let expected = format!(
                "contents differ from the lock: expected contents_sha256 {FILES_SHA256}, got "
            );
            refuses(&expected, &archive);
            let (_dir, lock, _) = fixture(&archive);
            let error = format!("{:#}", load(&lock).unwrap_err());
            let (_, actual) = error.split_once(&expected).unwrap();
            let accepted = std::fs::read_to_string(&lock)
                .unwrap()
                .replace(FILES_SHA256, actual);
            std::fs::write(&lock, accepted).unwrap();
            prepare(&lock).unwrap();
        }
    }

    #[test]
    fn checks_archive_digest_identity_and_dependencies() {
        let with = |field, value| package_with(|p| p[0] = manifest(field, value));
        let (_dir, lock, _) = fixture(&with("dependencies", Value::Null));
        assert!(load(&lock).is_ok());
        let wrong = std::fs::read_to_string(&lock)
            .unwrap()
            .replace("test-package", "wrong-package");
        std::fs::write(&lock, wrong).unwrap();
        assert!(format!("{:#}", load(&lock).unwrap_err()).contains("identity mismatch"));

        refuses("unreadable archive", b"tampered");
        refuses(
            "missing package/package.json",
            &package_with(|p| drop(p.remove(0))),
        );
        refuses(
            "invalid package/package.json",
            &package_with(|p| p[0].2.clear()),
        );
        refuses("identity mismatch", &with("name", json!("other")));
        refuses("identity mismatch", &with("version", json!("1.0.1")));
        for versions in [
            json!(["4.3.0"]),
            json!(["4.0.1", "4.3.0"]),
            json!([]),
            json!("4.0.1"),
            Value::Null,
        ] {
            refuses(
                "package must target R4 4.0.1",
                &with("fhirVersions", versions),
            );
        }
        for missing in [
            json!({"missing-dependency":"1.0.0"}),
            json!({"hl7.fhir.r4.core":"4.3.0"}),
        ] {
            refuses(
                "missing or incompatible dependency",
                &with("dependencies", missing),
            );
        }
        refuses(
            "invalid dependencies",
            &with("dependencies", json!(["hl7.fhir.r4.core"])),
        );
    }

    #[test]
    fn refuses_archives_that_leave_open_what_the_checksum_stands_for() {
        // With a line break in its path, one file gives the same lines as two.
        let mut forged = package();
        let (_, path, data) = forged.remove(2);
        let line = format!("\n{}  ", hex::encode(Sha256::digest(data)));
        forged[1].1.extend([line.as_bytes(), &path].concat());
        let files = forged[1..].iter().cloned();
        let files = files.map(|(_, path, data)| (String::from_utf8(path).unwrap(), data));
        assert_eq!(contents_sha256(&files.collect()), FILES_SHA256);
        refuses("unsafe archive path", &package_with(|p| *p = forged));

        let and = |path: &[u8]| package_with(|p| p.push(file(path, "{}")));
        refuses("unsafe archive path", &and(b"package/a\rb.json"));
        refuses("unsafe archive path", &and(b"package/a\\b.json"));
        refuses("unsafe archive path", &and(b"package/../a.json"));
        refuses("unsafe archive path", &and(b"/package/a.json"));
        refuses("archive path is not UTF-8", &and(b"package/\xff.json"));
        refuses("duplicate archive path: LICENSE", &and(b"LICENSE"));
        refuses("duplicate archive path: LICENSE", &and(b".//LICENSE"));
        refuses(
            "duplicate archive path: package/package.json",
            &and(MANIFEST.as_bytes()),
        );
        for kind in [EntryType::Symlink, EntryType::Link] {
            let link = package_with(|p| p.push(entry(kind, "package/a.json", "")));
            refuses("not a regular file: package/a.json", &link);
        }
    }

    /// Up to v0.1.0-alpha.2 there was `sha256`, for the archive's own bytes.
    #[test]
    fn refuses_a_lock_of_the_old_form_or_with_a_broken_or_repeated_entry() {
        let (_dir, path, _) = fixture(&package_with(|_| ()));
        let lock = std::fs::read_to_string(&path).unwrap();
        let package = &lock[lock.find('[').unwrap() + 1..lock.rfind(']').unwrap()];
        for (reason, changed) in [
            (
                "unknown field `sha256`",
                lock.replace("contents_sha256", "sha256"),
            ),
            (
                "invalid checksum: d69aefcc",
                lock.replace(FILES_SHA256, "d69aefcc"),
            ),
            (
                "duplicate package: test-package",
                lock.replace(package, &format!("{package},{package}")),
            ),
        ] {
            std::fs::write(&path, changed).unwrap();
            for error in [prepare(&path).unwrap_err(), load(&path).unwrap_err()] {
                assert!(format!("{error:#}").contains(reason), "{error:#}");
            }
        }
    }

    #[test]
    fn prepare_needs_no_network_for_files_in_place_and_rejects_different_ones() {
        let pinned = package_with(|_| ());
        let (dir, lock, file) = fixture(&pinned);
        let example = dir.path().join("example.json");
        std::fs::write(&example, "{}").unwrap();
        let mut with_example: Value =
            serde_json::from_slice(&std::fs::read(&lock).unwrap()).unwrap();
        // `printf '{}' | shasum -a 256`
        with_example["fixtures"] = json!([{"file":"example.json","source":"https://127.0.0.1:1/example.json","sha256":"44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"}]);
        std::fs::write(&lock, with_example.to_string()).unwrap();
        let error = || format!("{:#}", prepare(&lock).unwrap_err());

        prepare(&lock).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), pinned);
        assert!(load(&lock).is_ok());

        for (path, reason) in [
            (
                &example,
                "file differs from the lock: expected sha256 44136fa3",
            ),
            (&file, "unreadable archive"),
        ] {
            std::fs::write(path, b"tampered").unwrap();
            let expected = format!("existing file {}: {reason}", path.display());
            assert!(error().contains(&expected), "{}", error());
            assert_eq!(std::fs::read(path).unwrap(), b"tampered");
        }

        std::fs::remove_file(&file).unwrap();
        assert!(
            error().contains("download https://127.0.0.1:1/package.tgz: "),
            "{}",
            error()
        );
        assert!(!file.exists());
    }

    #[test]
    fn prepare_keeps_a_download_only_if_it_matches_the_lock_and_came_over_https() {
        let (_dir, lock, file) = fixture(b"");
        std::fs::remove_file(&file).unwrap();
        let changed = package_with(|p| p[1].2[0] ^= 1);
        let error = prepare_from(&lock, |_| Ok(changed.clone())).unwrap_err();
        let expected = "test-package 1.0.0: download https://127.0.0.1:1/package.tgz: contents differ from the lock: expected contents_sha256 ";
        assert!(format!("{error:#}").starts_with(expected), "{error:#}");
        assert!(!file.exists());

        let repacked = package_with(|p| p.reverse());
        prepare_from(&lock, |_| Ok(repacked.clone())).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), repacked);

        std::fs::remove_file(&file).unwrap();
        let plain = std::fs::read_to_string(&lock)
            .unwrap()
            .replace("https://", "http://");
        std::fs::write(&lock, plain).unwrap();
        let error = format!("{:#}", prepare(&lock).unwrap_err());
        assert!(error.contains("package sources must use HTTPS"), "{error}");
        assert!(!file.exists());
    }
}
