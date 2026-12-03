use std::{
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::Stdio,
};

use color_eyre::{
    Result,
    eyre::{ContextCompat, WrapErr, bail, ensure},
};
use repository::Repository;
use serde::{Deserialize, Serialize};
use tokio::{fs, io::AsyncReadExt, process::Command};

const NIX_INSTALLER_URL: &str =
    "https://releases.nixos.org/nix/nix-2.34.8/nix-2.34.8-aarch64-linux.tar.xz";
const NIX_INSTALLER_SHA256: &str =
    "b4e565fe4db5c352547b8146488cab81db06be89301a4c67b081c76f1e457760";
const STORE_PATH_PREFIX: &str = "/nix/store/";
const NIX32: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
const MAX_NARINFO_SIZE: u64 = 1024 * 1024;
const MAX_CACHE_INFO_SIZE: u64 = 4096;

#[derive(Deserialize, Serialize)]
struct Manifest {
    root: PathBuf,
    #[serde(flatten)]
    runtime: Runtime,
}

#[derive(Deserialize, Serialize)]
struct Runtime {
    runtime_version: String,
    system: String,
    l4t: String,
}

impl Manifest {
    fn validate(&self, version: &str) -> Result<&str> {
        ensure!(
            self.runtime.runtime_version == version,
            "runtime bundle version mismatch: expected {version}, found {}",
            self.runtime.runtime_version
        );
        ensure!(
            self.runtime.system == "aarch64-linux" && self.runtime.l4t == "36.4.3",
            "unsupported runtime platform"
        );
        self.root
            .to_str()
            .and_then(|path| path.strip_prefix(STORE_PATH_PREFIX))
            .filter(|name| {
                store_path_hash(name).is_some_and(|hash| &name[hash.len()..] == "-hulk-runtime")
            })
            .wrap_err("invalid runtime root path")
    }
}

pub(super) async fn validate(bundle: &Path, version: &str) -> Result<PathBuf> {
    let bundle = fs::canonicalize(bundle)
        .await
        .wrap_err("failed to resolve runtime bundle")?;
    let manifest_path = bundle.join("manifest.json");
    bundle_file_metadata(&manifest_path).await?;
    let manifest: Manifest = serde_json::from_slice(&fs::read(manifest_path).await?)
        .wrap_err("invalid runtime bundle manifest")?;
    let root = manifest.validate(version)?;
    verify_installer(&bundle).await?;
    validate_cache(&bundle.join("cache"), root).await?;
    Ok(bundle)
}

// Check the local cache closure and the compressed bytes listed in its metadata.
// This does not decompress NARs or authenticate the cache metadata.
async fn validate_cache(cache: &Path, root: &str) -> Result<()> {
    validate_cache_info(&cache.join("nix-cache-info"))
        .await
        .wrap_err("invalid nix-cache-info in runtime bundle")?;

    let mut pending = vec![root.to_owned()];
    let mut seen = HashSet::from([root.to_owned()]);
    while let Some(name) = pending.pop() {
        let references = validate_cache_entry(cache, &name)
            .await
            .wrap_err_with(|| format!("invalid cache entry for {STORE_PATH_PREFIX}{name}"))?;
        for reference in references {
            if seen.insert(reference.clone()) {
                pending.push(reference);
            }
        }
    }
    Ok(())
}

async fn validate_cache_info(path: &Path) -> Result<()> {
    // This also rejects symlinks in the cache directory path.
    bundle_file_metadata(path).await?;
    let mut contents = String::new();
    fs::File::open(path)
        .await?
        .take(MAX_CACHE_INFO_SIZE + 1)
        .read_to_string(&mut contents)
        .await?;
    ensure!(
        contents.len() as u64 <= MAX_CACHE_INFO_SIZE,
        "file too large"
    );

    // Nix matches keys literally and trims whitespace from their values.
    let mut store_dirs = contents
        .split('\n')
        .filter_map(|line| line.strip_prefix("StoreDir:"));
    let store_dir = store_dirs.next().wrap_err("missing StoreDir")?;
    ensure!(store_dirs.next().is_none(), "duplicate StoreDir");
    ensure!(
        store_dir.trim_matches([' ', '\t', '\r']) == "/nix/store",
        "expected StoreDir /nix/store, found {store_dir:?}"
    );
    Ok(())
}

async fn validate_cache_entry(cache: &Path, name: &str) -> Result<Vec<String>> {
    let hash = store_path_hash(name).wrap_err("invalid store path name")?;
    let narinfo = cache.join(format!("{hash}.narinfo"));
    bundle_file_metadata(&narinfo).await?;
    let mut contents = String::new();
    fs::File::open(&narinfo)
        .await?
        .take(MAX_NARINFO_SIZE + 1)
        .read_to_string(&mut contents)
        .await
        .wrap_err_with(|| format!("failed to read {}", narinfo.display()))?;
    ensure!(
        contents.len() as u64 <= MAX_NARINFO_SIZE,
        "narinfo is too large: {}",
        narinfo.display()
    );
    let info = NarInfo::parse(&contents, &format!("{STORE_PATH_PREFIX}{name}"))?;

    let payload = cache.join(info.url);
    let metadata = bundle_file_metadata(&payload).await?;
    ensure!(
        metadata.len() == info.file_size,
        "cache payload size mismatch: {} (expected {}, found {})",
        payload.display(),
        info.file_size,
        metadata.len()
    );
    ensure!(
        checksum(&payload).await? == info.file_hash,
        "cache payload checksum mismatch: {}",
        payload.display()
    );
    Ok(info
        .references
        .split(' ')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect())
}

async fn bundle_file_metadata(path: &Path) -> Result<std::fs::Metadata> {
    let resolved = fs::canonicalize(path)
        .await
        .wrap_err_with(|| format!("failed to resolve bundle file {}", path.display()))?;
    // The bundle directory is already canonical. Upload preserves symlinks, so
    // reject entries and parent directories that may only resolve locally.
    ensure!(
        resolved == path,
        "symlink in bundle file path: {}",
        path.display()
    );
    let metadata = fs::metadata(path).await?;
    ensure!(
        metadata.is_file(),
        "not a regular bundle file: {}",
        path.display()
    );
    Ok(metadata)
}

fn store_path_hash(basename: &str) -> Option<&str> {
    let (hash, name) = basename.split_at_checked(32)?;
    let name = name.strip_prefix('-')?;
    (!name.is_empty()
        && name.len() <= 211
        && !matches!(name.split('-').next(), Some("." | ".."))
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+._?=-".contains(&byte))
        && hash.bytes().all(|byte| NIX32.contains(&byte)))
    .then_some(hash)
}

struct NarInfo<'a> {
    url: &'a str,
    file_size: u64,
    file_hash: String,
    references: &'a str,
}

impl<'a> NarInfo<'a> {
    fn parse(contents: &'a str, requested: &str) -> Result<Self> {
        let mut fields = HashMap::new();
        for line in contents
            .strip_suffix('\n')
            .wrap_err("unterminated narinfo")?
            .split('\n')
        {
            ensure!(
                !line.bytes().any(|byte| byte.is_ascii_control()),
                "control character in narinfo"
            );
            let (field, value) = line.split_once(':').wrap_err("malformed narinfo field")?;
            let value = value
                .strip_prefix(' ')
                .wrap_err("malformed narinfo field")?;
            if matches!(
                field,
                "StorePath"
                    | "URL"
                    | "Compression"
                    | "FileHash"
                    | "FileSize"
                    | "NarHash"
                    | "NarSize"
                    | "References"
            ) {
                ensure!(
                    fields.insert(field, value).is_none(),
                    "duplicate narinfo field {field}"
                );
            }
        }
        let field = |key| {
            fields
                .get(key)
                .copied()
                .wrap_err_with(|| format!("missing narinfo field {key}"))
        };
        ensure!(
            field("StorePath")? == requested,
            "narinfo StorePath does not match {requested}"
        );
        ensure!(
            field("Compression")? == "zstd",
            "expected zstd cache compression"
        );
        let url = field("URL")?;
        ensure!(
            url.split('/').all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            }),
            "unsafe cache payload URL: {url}"
        );
        let size = |key| -> Result<u64> {
            let value = field(key)?;
            ensure!(
                value.bytes().all(|byte| byte.is_ascii_digit()),
                "invalid narinfo {key}"
            );
            value
                .parse()
                .wrap_err_with(|| format!("invalid narinfo {key}"))
        };
        ensure!(size("NarSize")? > 0, "narinfo NarSize is zero");
        ensure!(
            sha256_hex(field("NarHash")?).is_some(),
            "invalid narinfo NarHash"
        );
        let file_size = size("FileSize")?;
        ensure!(file_size > 0, "narinfo FileSize is zero");
        let file_hash = sha256_hex(field("FileHash")?).wrap_err("invalid narinfo FileHash")?;
        Ok(Self {
            url,
            file_size,
            file_hash,
            references: field("References")?,
        })
    }
}

fn sha256_hex(hash: &str) -> Option<String> {
    let hash = hash.strip_prefix("sha256:")?;
    if hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(hash.to_ascii_lowercase());
    }
    if hash.len() != 52 {
        return None;
    }

    // Nix's BaseNix32 puts the low five bits of the first byte in the last
    // digit; the digits can straddle two bytes and any padding must be zero.
    let mut bytes = [0_u8; 32];
    for (index, character) in hash.bytes().rev().enumerate() {
        let digit = NIX32.iter().position(|&byte| byte == character)? as u16;
        let bit = index * 5;
        let bits = digit << (bit % 8);
        bytes[bit / 8] |= bits as u8;
        if bits > 0xff {
            *bytes.get_mut(bit / 8 + 1)? |= (bits >> 8) as u8;
        }
    }
    Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(super) async fn prepare(
    repository: &Repository,
    jobs: NonZeroUsize,
    remote: Option<&str>,
) -> Result<PathBuf> {
    let version = repository.read_runtime_version().await?;
    let destination = repository
        .resolve_data_home()
        .await?
        .join("image")
        .join(&version);
    if fs::try_exists(&destination).await? {
        let bundle = validate(&destination, &version).await?;
        eprintln!("Using offline bundle: {}", bundle.display());
        return Ok(bundle);
    }

    let destination = std::path::absolute(destination)?;
    let parent = destination
        .parent()
        .wrap_err("runtime bundle path has no parent")?;
    fs::create_dir_all(parent).await?;
    // Publish only a finished bundle. Failed preparation leaves no cache entry.
    let temporary = tempfile::Builder::new()
        .prefix(".hulks-")
        .tempdir_in(parent)?;
    let result = temporary.path().join("result");
    let store = remote.map(|host| format!("ssh-ng://{host}"));
    // Keep Nix's temporary archives off the potentially quota-limited /tmp tmpfs.
    let nix_tmp = tempfile::tempdir_in("/var/tmp")
        .wrap_err("failed to create Nix temporary directory in /var/tmp")?;
    eprintln!("Preparing package bundle at {}", destination.display());
    eprintln!(
        "Building runtime ({})...",
        store.as_deref().unwrap_or("local Nix store")
    );
    let mut build = Command::new("nix");
    build
        .env("TMPDIR", nix_tmp.path())
        .current_dir(&repository.root)
        .args([
            "--extra-experimental-features",
            "nix-command flakes",
            "build",
            "--log-format",
            "bar-with-logs",
            "--print-build-logs",
            ".#packages.aarch64-linux.hulk-runtime",
            "--no-update-lock-file",
            "--max-jobs",
            "1",
            "--cores",
        ])
        .arg(jobs.to_string());

    let root = if let Some(store) = &store {
        // shortcut: remote output is unpinned during export; add a remote GC root if builders run concurrent GC.
        build
            .args(["--store", store, "--no-link", "--print-out-paths"])
            .stderr(Stdio::inherit());
        let output = build
            .output()
            .await
            .wrap_err("failed to start building hulk-runtime environment")?;
        ensure!(
            output.status.success(),
            "building hulk-runtime environment failed: {}",
            output.status
        );
        PathBuf::from(String::from_utf8(output.stdout)?.trim())
    } else {
        build.arg("--out-link").arg(&result);
        run(&mut build, "building hulk-runtime environment").await?;
        fs::read_link(&result).await?
    };
    eprintln!("Exporting runtime to the local bundle cache...");
    export_cache(&root, temporary.path(), nix_tmp.path(), store.as_deref()).await?;
    let metadata_path = root.join("share/hulk-runtime/runtime.json");
    let metadata = if let Some(store) = &store {
        let output = Command::new("nix")
            .env("TMPDIR", nix_tmp.path())
            .args([
                "--extra-experimental-features",
                "nix-command",
                "store",
                "cat",
            ])
            .args(["--store", store])
            .arg(&metadata_path)
            .stderr(Stdio::inherit())
            .output()
            .await
            .wrap_err("failed to read remote runtime metadata")?;
        ensure!(
            output.status.success(),
            "reading remote runtime metadata failed: {}",
            output.status
        );
        output.stdout
    } else {
        fs::read(&metadata_path)
            .await
            .wrap_err("failed to read runtime metadata")?
    };
    let runtime = serde_json::from_slice(&metadata)?;
    let manifest = Manifest { root, runtime };
    fs::write(
        temporary.path().join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )
    .await?;
    eprintln!("Downloading Nix installer...");
    download_installer(temporary.path()).await?;
    eprintln!("Verifying offline bundle...");
    validate(temporary.path(), &version).await?;
    if store.is_none() {
        fs::remove_file(&result).await?;
    }
    fs::rename(temporary.path(), &destination)
        .await
        .wrap_err("failed to publish package bundle")?;
    eprintln!("Prepared offline bundle: {}", destination.display());
    Ok(destination)
}

async fn export_cache(
    root: &Path,
    bundle: &Path,
    nix_tmp: &Path,
    store: Option<&str>,
) -> Result<()> {
    let mut copy = Command::new("nix");
    copy.env("TMPDIR", nix_tmp)
        .args([
            "--extra-experimental-features",
            "nix-command",
            "copy",
            "--log-format",
            "bar-with-logs",
            "--to",
        ])
        .arg(format!(
            "file://{}?compression=zstd",
            bundle.join("cache").display()
        ))
        .arg(root);
    if let Some(store) = store {
        copy.args(["--from", store]);
    }
    run(&mut copy, "exporting runtime binary cache").await
}

async fn download_installer(bundle: &Path) -> Result<()> {
    run(
        Command::new("curl")
            .args(["--fail", "--location", "--output"])
            .arg(bundle.join("nix-installer.tar.xz"))
            .arg(NIX_INSTALLER_URL),
        "downloading Nix installer",
    )
    .await
}

async fn verify_installer(bundle: &Path) -> Result<()> {
    let installer = bundle.join("nix-installer.tar.xz");
    bundle_file_metadata(&installer).await?;
    ensure!(
        checksum(&installer).await? == NIX_INSTALLER_SHA256,
        "Nix installer checksum mismatch: {}",
        installer.display()
    );
    Ok(())
}

async fn checksum(path: &Path) -> Result<String> {
    let output = Command::new("sha256sum")
        // --zero disables the filename escaping that can prefix the digest.
        .args(["--zero", "--"])
        .arg(path)
        .output()
        .await
        .wrap_err_with(|| format!("failed to checksum {}", path.display()))?;
    ensure!(
        output.status.success(),
        "failed to checksum {} ({}): {}",
        path.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let digest = output
        .stdout
        .get(..64)
        .filter(|bytes| bytes.iter().all(u8::is_ascii_hexdigit))
        .wrap_err("invalid sha256sum output")?;
    Ok(std::str::from_utf8(digest)?.to_owned())
}

async fn run(command: &mut Command, operation: &str) -> Result<()> {
    let status = command
        .status()
        .await
        .wrap_err_with(|| format!("failed to start {operation}"))?;
    if !status.success() {
        bail!("{operation} failed: {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "00000000000000000000000000000000-hulk-runtime";
    const MIDDLE: &str = "11111111111111111111111111111111-middle";
    const LEAF: &str = "22222222222222222222222222222222-leaf";
    const PAYLOAD: &[u8] = b"payload";
    // `nix hash convert --hash-algo sha256 --to nix32` of SHA-256("payload").
    const FILE_HASH: &str = "sha256:1r9mm7am5f7ra9ll59s8wxz6s2q33c6asmfg8xqwfdz7apnmk7r3";

    fn narinfo(name: &str, url: &str, references: &str) -> String {
        format!(
            "StorePath: {STORE_PATH_PREFIX}{name}\nURL: {url}\nCompression: zstd\n\
             FileHash: {FILE_HASH}\nFileSize: 7\n\
             NarHash: sha256:1066dvxb7w86mn672l4c2s4rswx4n64jvbqv5mql9a0l247ch37p\n\
             NarSize: 144\nReferences: {references}\n"
        )
    }

    async fn cache(entries: &[(&str, &str, &str)]) -> Result<tempfile::TempDir> {
        let cache = tempfile::tempdir_in("/tmp")?;
        fs::create_dir(cache.path().join("nar")).await?;
        fs::write(
            cache.path().join("nix-cache-info"),
            "StoreDir: /nix/store\n",
        )
        .await?;
        for (name, url, refs) in entries {
            fs::write(
                cache.path().join(format!("{}.narinfo", &name[..32])),
                narinfo(name, url, refs),
            )
            .await?;
            fs::write(cache.path().join(url), PAYLOAD).await?;
        }
        Ok(cache)
    }

    #[tokio::test]
    async fn rejects_symlinked_bundle_files_and_cache_directory() -> Result<()> {
        let bundle = tempfile::tempdir_in("/tmp")?;
        let outside = tempfile::tempdir_in("/tmp")?;
        let manifest = outside.path().join("manifest.json");
        fs::write(
            &manifest,
            format!(
                r#"{{"root":"{STORE_PATH_PREFIX}{ROOT}","runtime_version":"2.1.0","system":"aarch64-linux","l4t":"36.4.3"}}"#
            ),
        )
        .await?;
        fs::symlink(manifest, bundle.path().join("manifest.json")).await?;
        let error = validate(bundle.path(), "2.1.0").await.unwrap_err();
        assert!(format!("{error:#}").contains("symlink in bundle file path"));

        let installer = outside.path().join("nix-installer.tar.xz");
        fs::write(&installer, b"not an installer").await?;
        fs::symlink(installer, bundle.path().join("nix-installer.tar.xz")).await?;
        let error = verify_installer(bundle.path()).await.unwrap_err();
        assert!(format!("{error:#}").contains("symlink in bundle file path"));

        let cache = cache(&[(ROOT, "nar/root.nar.zst", "")]).await?;
        let linked_cache = bundle.path().join("cache");
        fs::symlink(cache.path(), &linked_cache).await?;
        let error = validate_cache(&linked_cache, ROOT).await.unwrap_err();
        assert!(format!("{error:#}").contains("symlink in bundle file path"));

        let info = cache.path().join("nix-cache-info");
        let outside_info = outside.path().join("nix-cache-info");
        fs::rename(&info, &outside_info).await?;
        fs::symlink(outside_info, &info).await?;
        let error = validate_cache(cache.path(), ROOT).await.unwrap_err();
        assert!(format!("{error:#}").contains("symlink in bundle file path"));
        Ok(())
    }

    #[tokio::test]
    async fn requires_unambiguous_robot_store_in_cache_info() -> Result<()> {
        let cache = cache(&[(ROOT, "nar/root.nar.zst", "")]).await?;
        let path = cache.path().join("nix-cache-info");
        fs::write(&path, "Priority: 40\nStoreDir: /nix/store\n").await?;
        validate_cache(cache.path(), ROOT).await?;

        let oversized = format!("StoreDir: /nix/store\n{}", " ".repeat(4096));
        for (contents, problem) in [
            ("Priority: 40\n", "missing StoreDir"),
            ("StoreDir: /other/store\n", "expected StoreDir /nix/store"),
            (
                "StoreDir: /nix/store\nStoreDir: /nix/store\n",
                "duplicate StoreDir",
            ),
            (&oversized, "file too large"),
        ] {
            fs::write(&path, contents).await?;
            let error = validate_cache(cache.path(), ROOT).await.unwrap_err();
            assert!(format!("{error:#}").contains(problem));
        }
        Ok(())
    }

    #[tokio::test]
    async fn requires_complete_transitive_cache() -> Result<()> {
        let cache = cache(&[
            (ROOT, "nar/root.nar.zst", &format!("{MIDDLE} {ROOT}")),
            (MIDDLE, "nar/middle.nar.zst", LEAF),
            (LEAF, "nar/leaf.nar.zst", MIDDLE),
        ])
        .await?;
        validate_cache(cache.path(), ROOT).await?;

        let payload = cache.path().join("nar/leaf.nar.zst");
        fs::remove_file(&payload).await?;
        let error = validate_cache(cache.path(), ROOT).await.unwrap_err();
        assert!(format!("{error:#}").contains("nar/leaf.nar.zst"));
        fs::write(payload, PAYLOAD).await?;

        fs::remove_file(cache.path().join(format!("{}.narinfo", &LEAF[..32]))).await?;
        let error = validate_cache(cache.path(), ROOT).await.unwrap_err();
        assert!(format!("{error:#}").contains(&format!("{}.narinfo", &LEAF[..32])));
        Ok(())
    }

    #[tokio::test]
    async fn rejects_corrupt_or_truncated_payloads() -> Result<()> {
        let cache = cache(&[(ROOT, "nar/root.nar.zst", "")]).await?;
        for (bytes, problem) in [(&b"payloae"[..], "checksum"), (&b"payloa"[..], "size")] {
            fs::write(cache.path().join("nar/root.nar.zst"), bytes).await?;
            let error = validate_cache(cache.path(), ROOT).await.unwrap_err();
            assert!(format!("{error:#}").contains(&format!("payload {problem} mismatch")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn rejects_unsafe_payload_paths() -> Result<()> {
        let cache = cache(&[(ROOT, "nar/root.nar.zst", "")]).await?;
        let metadata = cache.path().join(format!("{}.narinfo", &ROOT[..32]));
        for url in [
            "../outside.nar.zst",
            "/tmp/outside.nar.zst",
            "https://example.com/nar.zst",
        ] {
            fs::write(&metadata, narinfo(ROOT, url, "")).await?;
            let error = validate_cache(cache.path(), ROOT).await.unwrap_err();
            assert!(format!("{error:#}").contains("unsafe cache payload URL"));
        }
        let outside = tempfile::NamedTempFile::new_in("/tmp")?;
        fs::write(outside.path(), PAYLOAD).await?;
        fs::symlink(outside.path(), cache.path().join("nar/linked.nar.zst")).await?;
        fs::write(metadata, narinfo(ROOT, "nar/linked.nar.zst", "")).await?;
        let error = validate_cache(cache.path(), ROOT).await.unwrap_err();
        assert!(format!("{error:#}").contains("symlink in bundle file path"));
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_mismatched_metadata() {
        let requested = format!("{STORE_PATH_PREFIX}{ROOT}");
        let valid = narinfo(ROOT, "nar/root.nar.zst", "");
        assert!(NarInfo::parse(&valid, &requested).is_ok());
        for invalid in [
            narinfo(MIDDLE, "nar/root.nar.zst", ""),
            format!("{valid}References: {LEAF}\n"),
            format!("{valid}URL:nar/duplicate.nar.zst: 0\n"),
            valid.replace("sha256:1r9", "sha256:2r9"), // nonzero Nix32 padding
        ] {
            assert!(NarInfo::parse(&invalid, &requested).is_err());
        }
    }

    #[test]
    fn rejects_incompatible_or_unsafe_manifests() -> Result<()> {
        let manifest: Manifest = serde_json::from_str(
            r#"{
                "root": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hulk-runtime",
                "runtime_version": "2.1.0",
                "system": "aarch64-linux",
                "l4t": "36.4.3"
            }"#,
        )?;
        manifest.validate("2.1.0")?;
        for (field, value) in [
            ("runtime_version", "1.0.3"),
            ("system", "x86_64-linux"),
            ("l4t", "36.4.0"),
            ("root", "/nix/store/../../etc/passwd"),
            (
                "root",
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hulk-runtime;id",
            ),
        ] {
            let mut invalid = serde_json::to_value(&manifest)?;
            invalid[field] = value.into();
            let invalid: Manifest = serde_json::from_value(invalid)?;
            assert!(
                invalid.validate("2.1.0").is_err(),
                "accepted {field}={value}"
            );
        }
        Ok(())
    }
}
