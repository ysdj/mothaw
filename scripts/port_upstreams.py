"""Translate the published tables consumed by Young Router into Rust literals."""
from __future__ import annotations

import ast
import io
import json
import re
import tarfile
import tempfile
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1] / "src/upstream"
SOURCES = {
    "context-attachment-manager": ("chipfighter/context-attachment-manager", "plugin/src/core/mcp-line.ts"),
    "dsh-our-free-model": ("Ebony-Vinyl/dsh-our-free-model", "src/catalog.js"),
    "llm-fingerprint-detector": ("ToseaAI/llm-fingerprint-detector", "src/constants.ts"),
}


def download(url):
    with urllib.request.urlopen(url, timeout=45) as response:
        return response.read()


def field(text, pattern):
    match = re.search(pattern, text, re.MULTILINE)
    if not match:
        raise ValueError(f"Unsupported upstream declaration {pattern}")
    return match[1]


def quoted(value):
    if not isinstance(value, str) or not value.isprintable():
        raise ValueError("Invalid text in published model data")
    return json.dumps(value, ensure_ascii=False)


def vision(source):
    block = field(source, r"DEFAULT_HTTP_PROVIDERS\s*=\s*\[([^\]]+)\]")
    block = re.sub(r"^\s*//[^\n]*", "", block, flags=re.MULTILINE)
    rows = []
    for line in re.findall(r"\{([^{}]+)\}", block):
        row = ast.literal_eval(re.sub(r"\b(\w+)\s*:(?=\s)", r"'\1':", "{" + line + "}"))
        if row['apiKeyEnv'] or row['baseURL'] != 'https://oai.endpoints.kepler.ai.cloud.ovh.net/v1':
            raise ValueError("Changed default vision endpoint requires a transport update")
        rows.append(f"    ({quoted(row['model'])}, {quoted(row['name'])}, {int(row['maxTokens'])}),")
    if not rows:
        raise ValueError("No default vision providers")
    return {"generated/vision.rs": "const DEFAULT_HTTP_PROVIDERS: &[(&str, &str, i64)] = &[\n" + "\n".join(rows) + "\n];\n"}


def free_models(source):
    always = ast.literal_eval(field(source, r"ALWAYS_FREE\s*=\s*new Set\((\[[^\]]+\])\)"))
    table = field(source, r"FREE_ID_OVERRIDES\s*=\s*\{([\s\S]+?)^\}")
    table = re.sub(r"//[^\n]*", "", table)
    rows = re.findall(r"^  '([^']+)':\s*\{((?:[^{}]|\{[^{}]*\})*)\}", table, re.MULTILINE)
    if not rows or len(rows) != len(re.findall(r"^  \S[^\n]*:\s*\{", table, re.MULTILINE)):
        raise ValueError("Unsupported free model table")
    measured = []
    result = ['const ALWAYS_FREE: &[&str] = &[' + ', '.join(map(quoted, always)) + '];',
              "fn exact_capabilities(id: &str) -> Option<(u64, u64, bool, &'static [&'static str])> {", "    Some(match id {"]
    for model, data in rows:
        context = int(field(data, r"contextWindow:\s*([\d_]+)"))
        output = int(field(data, r"maxOutput:\s*([\d_]+)"))
        images = field(data, r"vision:\s*(true|false)")
        levels = ast.literal_eval(field(data, r"efforts:\s*(\[[^\]]+\])")) if 'efforts:' in data else []
        if re.search(r"measuredVision:\s*true", data):
            measured.append(quoted(model))
        efforts = ', '.join(map(quoted, levels))
        result.append(f'        {quoted(model)} => ({context}, {output}, {images}, &[{efforts}]),')
    result.extend(['        _ => return None,', '    })', '}'])
    result.append('const MEASURED_VISION: &[&str] = &[' + ', '.join(measured) + '];')
    families = field(source, r"\bCAPABILITIES\s*=\s*\[([\s\S]+?)^\]")
    result.append('const FAMILIES: &[(&str, u64, u64, bool)] = &[')
    for data in re.findall(r"\{([^{}]+)\}", families):
        pattern = field(data, r"match:\s*/([^/]+)/,")
        context = int(field(data, r"contextWindow:\s*([\d_]+)"))
        output = int(field(data, r"maxOutput:\s*([\d_]+)"))
        images = field(data, r"vision:\s*(true|false)")
        result.append(f'    ({quoted(pattern)}, {context}, {output}, {images}),')
    return {"generated/free_models.rs": '\n'.join(result + ['];', ''])}


def cam(source):
    expr = field(source, r"CODEX_IMAGE_LINE_BYTES\s*=\s*([\d_ *]+);")
    size = 1
    for factor in expr.split('*'):
        size *= int(factor)
    return {"generated/cam.rs": f"const LINE_LIMIT: usize = {size};\n"}


def precision(source):
    rust = []
    for name, symbol, kind in [
        ('CAP', 'PROBE_MAX_TOKENS', 'usize'), ('POST_CAP', 'POST_REASONING_MAX_TOKENS', 'usize'),
        ('MATCH', 'JSD_MATCH_THRESHOLD', 'f64'), ('MISMATCH', 'JSD_MISMATCH_THRESHOLD', 'f64'),
        ('FLOOR', 'MIN_COMPARABLE_CELLS', 'usize'), ('SPLIT_MIN', 'MIN_SPLIT_HALF_SAMPLES', 'usize'),
        ('SPLIT_WARN', 'SPLIT_HALF_WARN_THRESHOLD', 'f64'), ('SAMPLES', 'MIN_VALID_SAMPLES_PER_CELL', 'usize'),
        ('BASE_SELF', 'JSD_BASELINE_SELF', 'f64'), ('BASE_CROSS', 'JSD_BASELINE_CROSS_PROVIDER', 'f64'),
        ('BASE_DIFFERENT', 'JSD_BASELINE_DIFFERENT_MODEL', 'f64')]:
        value = field(source, rf"const {symbol}\s*=\s*([\d_.]+)")
        number = int(value) if kind == 'usize' else float(value)
        rust.append(f'const {name}: {kind} = {number};')
    return {"generated/precision.rs": '\n'.join(rust) + '\n'}


def modelprint(archive, root):
    path = "probe/identity/baselines.json"
    rows = json.loads((root / path).read_text(encoding="utf-8"))
    by_id = {row["stem"]: row for row in rows}
    fields = ("tok-english", "tok-chinese", "tok-code", "tok-emoji", "template-offset", "finish-vocab", "lp-geometry")
    count = 0
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:gz') as tar:
        for member in tar:
            if not member.isfile() or not re.fullmatch(r"[^/]+/fingerprints/[^/]+__[^/]+\.json", member.name):
                continue
            item = json.load(tar.extractfile(member))
            stem = Path(member.name).stem
            values = item['versions'][-1]['values']
            # The router normalizes the two error probes locally. Keep those
            # measurements and YR-only models when refreshing published rows.
            row = by_id.get(stem)
            if row is None:
                row = dict(stem=stem, model=item['model'], values={}, official=False)
                rows.append(row)
            row['values'].update({key: values[key] for key in fields if key in values})
            count += 1
    if not count:
        raise ValueError("No modelprint measurements")
    return {path: json.dumps(rows, ensure_ascii=False, indent=2) + '\n'}


def translate(name, version, root):
    if not re.fullmatch(r'v?\d+\.\d+\.\d+', version):
        raise ValueError(f"Unsupported {name} version {version}")
    if name == 'modelprint':
        return modelprint(download(f'https://codeload.github.com/unclecode/modelprint/tar.gz/refs/tags/{version}'), root)
    if name == 'dsh-vision-router':
        package = download(f'https://registry.npmjs.org/{name}/-/{name}-{version}.tgz')
        with tarfile.open(fileobj=io.BytesIO(package), mode='r:gz') as tar:
            return vision(tar.extractfile('package/lib/core-primitives.js').read().decode())
    if name not in SOURCES:
        raise ValueError(f'Rust port required before build: {name} {version}')
    repo, path = SOURCES[name]
    ref = 'HEAD' if name == 'llm-fingerprint-detector' else version
    source = download(f'https://raw.githubusercontent.com/{repo}/{ref}/{path}').decode()
    return {'context-attachment-manager': cam, 'dsh-our-free-model': free_models,
            'llm-fingerprint-detector': precision}[name](source)


def update(ports, changes, root=ROOT):
    outputs = {}
    for name, version, _previous in changes:
        outputs.update(translate(name, version, root))
    updated = {**ports, **{name: version for name, version, _previous in changes}}
    outputs['versions.json'] = json.dumps(updated, indent=2) + '\n'
    with tempfile.TemporaryDirectory(dir=root) as stage:
        for path, text in outputs.items():
            output = Path(stage) / path
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_text(text, encoding='utf-8')
        for path in outputs:
            target = root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            (Path(stage) / path).replace(target)
