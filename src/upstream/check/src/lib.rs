use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde_json::Value;
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    thread,
    time::Duration,
};
mod translate;

const RELEASES: &[(&str, &str)] = &[
    (
        "dsh-vision-router",
        "https://registry.npmjs.org/dsh-vision-router/latest",
    ),
    (
        "dsh-connect-workbuddy",
        "https://registry.npmjs.org/dsh-connect-workbuddy/latest",
    ),
    (
        "dsh-our-free-model",
        "https://github.com/Ebony-Vinyl/dsh-our-free-model.git/info/refs?service=git-upload-pack",
    ),
    (
        "context-attachment-manager",
        "https://github.com/chipfighter/context-attachment-manager.git/info/refs?service=git-upload-pack",
    ),
    (
        "modelprint",
        "https://github.com/unclecode/modelprint.git/info/refs?service=git-upload-pack",
    ),
    (
        "llm-fingerprint-detector",
        "https://raw.githubusercontent.com/ToseaAI/llm-fingerprint-detector/HEAD/package.json",
    ),
    ("lmfpd", "https://crates.io/api/v1/crates/lmfpd"),
    (
        "lmfpd-data",
        "https://registry.npmjs.org/lmfpd-data/latest",
    ),
];

const MODELPRINT_FINGERPRINTS: &str = "modelprint-fingerprints";
/// The checked-in Rust port is lmfpd 0.4.0. A newer published release needs a
/// reviewed port before this checker will let a build continue.
const LMFPD_RUST_PORT: &str = "0.4.0";

fn download(url: &str) -> Result<Vec<u8>> {
    for attempt in 0..3 {
        let request = ureq::get(url)
            .timeout(Duration::from_secs(30))
            .set("User-Agent", "Young-Router/upstream");
        let response = request.call();
        match response {
            Ok(response) => {
                let mut bytes = Vec::new();
                response.into_reader().read_to_end(&mut bytes)?;
                return Ok(bytes);
            }
            Err(ureq::Error::Status(code, _)) if code < 500 => bail!("HTTP {code} for {url}"),
            Err(error) if attempt == 2 => return Err(error.into()),
            _ => thread::sleep(Duration::from_millis(500)),
        }
    }
    unreachable!()
}

fn version(name: &str, data: &[u8]) -> Result<String> {
    let text = String::from_utf8_lossy(data);
    let semver = Regex::new(r"^v?(\d+)\.(\d+)\.(\d+)$")?;
    if text.trim_start().starts_with('{') {
        let package: Value = serde_json::from_slice(data)?;
        let tag = package["version"]
            .as_str()
            .or_else(|| package["crate"]["newest_version"].as_str())
            .context("missing package version")?;
        ensure!(semver.is_match(tag), "invalid {name} release");
        return Ok(tag.to_owned());
    }
    text.lines()
        .filter_map(|line| {
            let (_, tag) = line.split_once(" refs/tags/")?;
            let parts = semver.captures(tag)?;
            let key = [
                parts[1].parse::<u64>().ok()?,
                parts[2].parse().ok()?,
                parts[3].parse().ok()?,
            ];
            Some((key, tag))
        })
        .max()
        .map(|(_, tag)| tag.to_owned())
        .with_context(|| format!("no stable releases for {name}"))
}

fn tracked_ref(name: &str, data: &[u8]) -> Result<String> {
    // Git smart HTTP uses pkt-line framing. A ref line ends at NUL when it
    // carries capabilities; 0000 is a flush packet and ends the advertisement.
    let mut main = None;
    let mut at = 0;
    while at < data.len() {
        let length = std::str::from_utf8(
            data.get(at..at + 4)
                .context("truncated git packet header")?,
        )
        .ok()
        .and_then(|value| usize::from_str_radix(value, 16).ok())
        .context("invalid git packet header")?;
        at += 4;
        if length == 0 {
            continue;
        }
        ensure!(length >= 4, "invalid git packet length");
        let packet = data
            .get(at..at + length - 4)
            .context("truncated git packet")?;
        at += length - 4;
        let packet = packet.split(|byte| *byte == 0).next().unwrap_or_default();
        let mut fields = packet.split(|byte| byte.is_ascii_whitespace());
        let Some(sha) = fields.next() else {
            continue;
        };
        let Some(reference) = fields.next() else {
            continue;
        };
        // git's peel lines are `<sha> refs/heads/main^{}`. Only the exact
        // branch advertisement is the ref to use for the source archive.
        if reference != b"refs/heads/main" { continue; }
        let sha = std::str::from_utf8(sha)?;
        ensure!(
            main.is_none() && sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid tracked ref for {name}"
        );
        main = Some(sha.to_owned());
    }
    main.context("missing tracked ref target")
}

fn resolve() -> Result<Vec<(&'static str, String)>> {
    let metadata = std::env::var_os("YR_BUILD_METADATA");
    thread::scope(|scope| {
        let jobs = RELEASES
            .iter()
            .map(|&(name, url)| {
                let dir = metadata.as_deref();
                scope.spawn(move || -> Result<_> {
                    let data = match dir {
                        Some(dir) => fs::read(Path::new(dir).join(name))?,
                        None => download(url)?,
                    };
                    Ok((name, version(name, &data)?))
                })
            })
            .collect::<Vec<_>>();
        jobs.into_iter()
            .map(|job| job.join().expect("upstream lookup"))
            .collect()
    })
}

pub fn check(regenerate: bool) -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let resolved = resolve()?;
    let mut versions: Value = serde_json::from_slice(&fs::read(root.join("versions.json"))?)?;
    let mut outputs = Vec::new();
    // modelprint publishes a stable release tag separately from its daily
    // reference snapshots on main. Pinning only the tag freezes old
    // fingerprints until another release happens. Read both before each
    // build and generate from the exact main commit whose snapshots we use.
    let fingerprint_data = match std::env::var_os("YR_BUILD_METADATA") {
        Some(dir) => fs::read(Path::new(&dir).join(MODELPRINT_FINGERPRINTS))?,
        None => download("https://github.com/unclecode/modelprint.git/info/refs?service=git-upload-pack")?,
    };
    let fingerprints = tracked_ref(MODELPRINT_FINGERPRINTS, &fingerprint_data)?;
    for (name, latest) in resolved {
        println!("{name} latest: {latest}");
        if name == "modelprint" {
            println!("{MODELPRINT_FINGERPRINTS} latest: {fingerprints}");
        }
        let references_changed =
            name == "modelprint" && versions[MODELPRINT_FINGERPRINTS] != fingerprints;
        if name == "lmfpd" {
            ensure!(
                latest == LMFPD_RUST_PORT,
                "lmfpd {latest} needs a reviewed Rust port; bundled source is {LMFPD_RUST_PORT}"
            );
            if versions[name] != latest {
                versions[name] = latest.into();
                outputs.push(("versions.json", serde_json::to_string_pretty(&versions)?.into()));
            }
            continue;
        }
        if name == "lmfpd-data" {
            let generated = root.join("generated/dubias.rs");
            if versions[name] != latest || regenerate || !generated.is_file() {
                outputs.extend(translate::dubias(&latest)?);
                versions[name] = latest.into();
            }
            continue;
        }
        if versions[name] == latest
            && !references_changed
            && (!regenerate || name == "dsh-connect-workbuddy")
        {
            continue;
        }
        let source = if name == "modelprint" {
            &fingerprints
        } else {
            &latest
        };
        let (path, generated) = translate::port(root, name, source)
            .with_context(|| format!("cannot port {name} {latest}"))?;
        outputs.push((path, generated.into_bytes()));
        versions[name] = latest.into();
        if name == "modelprint" {
            versions[MODELPRINT_FINGERPRINTS] = fingerprints.clone().into();
        }
    }
    if outputs.is_empty() {
        return Ok(());
    }
    outputs.push((
        "versions.json",
        (serde_json::to_string_pretty(&versions)? + "\n").into_bytes(),
    ));
    publish(root, outputs)
}

fn publish(root: &Path, outputs: Vec<(&str, Vec<u8>)>) -> Result<()> {
    let mut pending = Vec::new();
    for (path, text) in outputs {
        let file = root.join(path);
        let dir = file.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&text)?;
        pending.push((file, tmp));
    }
    for (file, tmp) in pending {
        tmp.persist(&file)?;
        println!("updated {}", file.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_tag_order() {
        let tags = b"abcd refs/tags/v1.9.3\n1234 refs/tags/v1.10.1\n2345 refs/tags/v2.0.0-beta.1\n";
        assert_eq!(version("fixture", tags).unwrap(), "v1.10.1");
        assert!(version("fixture", b"{}").is_err());
    }

    #[test]
    fn tracked_ref_requires_the_exact_main_commit() {
        let commit = "9a944a961518b177c16b19630b03f9d4f580ce28";
        let head = format!("{commit} HEAD\0multi_ack symref=HEAD:refs/heads/main\n");
        let main = format!("{commit} refs/heads/main\n");
        let advertisement = format!(
            "001e# service=git-upload-pack\n0000{:04x}{head}0000{:04x}{main}0000",
            4 + head.len(),
            4 + main.len()
        );
        assert_eq!(
            tracked_ref("fixture", advertisement.as_bytes()).unwrap(),
            commit
        );
        for invalid in [
            {
                let line = format!("{commit} refs/heads/other\n");
                format!("{:04x}{line}", 4 + line.len())
            },
            {
                let line = format!("{}x refs/heads/main\n", &commit[1..]);
                format!("{:04x}{line}", 4 + line.len())
            },
            {
                let line = format!("{commit} refs/heads/other\0symref=HEAD:refs/heads/main\n");
                format!("{:04x}{line}", 4 + line.len())
            },
            String::new(),
        ] {
            assert!(tracked_ref("fixture", invalid.as_bytes()).is_err());
        }
    }
}
