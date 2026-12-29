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
];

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
    for (name, latest) in resolved {
        println!("{name} latest: {latest}");
        if versions[name] == latest && (!regenerate || name == "dsh-connect-workbuddy") {
            continue;
        }
        let generated = translate::port(root, name, &latest)
            .with_context(|| format!("cannot port {name} {latest}"))?;
        outputs.push(generated);
        versions[name] = latest.into();
    }
    if outputs.is_empty() {
        return Ok(());
    }
    outputs.push((
        "versions.json",
        serde_json::to_string_pretty(&versions)? + "\n",
    ));
    publish(root, outputs)
}

fn publish(root: &Path, outputs: Vec<(&str, String)>) -> Result<()> {
    let mut pending = Vec::new();
    for (path, text) in outputs {
        let file = root.join(path);
        let dir = file.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(text.as_bytes())?;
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
}
