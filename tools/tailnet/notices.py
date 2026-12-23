#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Collects the licenses of the Go modules the tailnet library links.

    uv run tools/tailnet/notices.py            # write the notices
    uv run tools/tailnet/notices.py --check    # fail when they are out of date

libstencil_tailnet.so (lib/tailnet/go, built by tools/tailnet/build.sh) carries
the Go modules its packages import, and Go's standard library and runtime. This
asks `go list -deps` for the packages the Android build links, for both ABIs
with the build's tags (tools/tailnet/omit.txt), and reads each module's license
files from the module cache: those beside every linked package and at the root
of its module. A text shared by several modules is printed once, naming them
all, in name order, so the same go.mod always gives the same file.

The result is tools/android/licenses/go-modules.txt, and the body of that
file's block in THIRD-PARTY-NOTICES.txt, which this rewrites in place (the
rest of that file is maintained by hand). Run it whenever lib/tailnet/go's
go.mod or omit.txt change. A module without a license file stops it: the
text has to come from the module's own repository.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import textwrap
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
GO_DIR = ROOT / 'lib' / 'tailnet' / 'go'
OMIT = ROOT / 'tools' / 'tailnet' / 'omit.txt'
LICENSES = ROOT / 'tools' / 'android' / 'licenses' / 'go-modules.txt'
NOTICES = ROOT / 'THIRD-PARTY-NOTICES.txt'
# What THIRD-PARTY-NOTICES.txt copies LICENSES under, as every other notice there.
RULE = '-' * 79
BLOCK = f'{RULE}\nSOURCE NOTICE: tools/android/licenses/go-modules.txt\n{RULE}\n\n'
# The ABIs of the APK's libraries: some modules are linked for one only.
ARCHES = ('arm64', 'amd64')
# A module's license files: LICENSE, LICENCE-MIT, COPYING.txt, NOTICE, PATENTS, UNLICENSE.
LICENSE_FILE = re.compile(r'^(licen[cs]e|copying|notice|patents|unlicense)([-_. ].*)?$', re.IGNORECASE)
# What such a name can also be: a source file about licenses.
SOURCE_SUFFIXES = {'.go', '.c', '.h', '.s', '.py', '.sh', '.js', '.json', '.yaml', '.yml', '.toml', '.mod', '.sum'}
STANDARD = 'Go standard library and runtime'


def fail(message: str) -> None:
    sys.exit(f'notices.py: {message}')


def tags() -> str:
    """The `-tags` of the library's build: one `ts_omit_` tag per name in omit.txt."""
    names: list[str] = []
    for line in OMIT.read_text().splitlines():
        names += line.split('#', 1)[0].split()
    return ','.join(f'ts_omit_{name}' for name in names)


def go(args: list[str], arch: str | None = None) -> str:
    """Runs the go command in lib/tailnet/go, for Android on `arch` when given."""
    env = {**os.environ, 'GOWORK': 'off'}
    if arch:
        env |= {'GOOS': 'android', 'GOARCH': arch, 'CGO_ENABLED': '1'}
    try:
        done = subprocess.run(['go', *args], cwd=GO_DIR, env=env, capture_output=True, text=True)
    except FileNotFoundError:
        fail('Go is not installed (macOS: brew install go; Linux: https://go.dev/dl)')
    if done.returncode:
        fail(f'go {" ".join(args)} failed:\n{done.stderr}')
    return done.stdout


def packages(arch: str) -> list[dict]:
    """The packages `go list -deps` finds for the library on `arch`."""
    decoder = json.JSONDecoder()
    out = go(['list', '-deps', '-json', '-tags', tags(), '.'], arch)
    found = []
    at = 0
    while at < len(out):
        if out[at].isspace():
            at += 1
            continue
        package, at = decoder.raw_decode(out, at)
        found.append(package)
    return found


def read(path: Path) -> str:
    """A license file's text, with Unix line ends and no blank lines around it."""
    return path.read_text(encoding='utf-8', errors='replace').replace('\r\n', '\n').strip('\n')


def license_files(directory: Path) -> list[Path]:
    """The license files directly in `directory`."""
    return sorted(
        path
        for path in directory.iterdir()
        if path.is_file() and LICENSE_FILE.match(path.name) and path.suffix.lower() not in SOURCE_SUFFIXES
    )


def collect() -> dict[str, set[str]]:
    """Each distinct license text, with the modules it belongs to as `path@version`."""
    # Module label -> (the module's directory, the directories of its linked packages).
    modules: dict[str, tuple[Path, set[Path]]] = {}
    for arch in ARCHES:
        for package in packages(arch):
            if package.get('Standard'):
                continue
            module = package.get('Module')
            if not module or module.get('Main'):
                continue
            source = module.get('Replace') or module
            label = f'{module["Path"]}@{module.get("Version", "")}'
            _, directories = modules.setdefault(label, (Path(source['Dir']), set()))
            directories.add(Path(package['Dir']))
    texts: dict[str, set[str]] = {}
    missing = []
    for label, (root, directories) in sorted(modules.items()):
        files: set[Path] = set()
        for directory in directories:
            # The package's own directory and every one above it up to the module's root.
            while True:
                files.update(license_files(directory))
                if directory == root or root not in directory.parents:
                    break
                directory = directory.parent
        if not files:
            missing.append(label)
        for path in files:
            texts.setdefault(read(path), set()).add(label)
    if missing:
        fail('no license file in the module cache for:\n  ' + '\n  '.join(missing))
    goroot = Path(go(['env', 'GOROOT']).strip())
    for name in ('LICENSE', 'PATENTS'):
        texts.setdefault(read(goroot / name), set()).add(STANDARD)
    return texts


def render(texts: dict[str, set[str]]) -> str:
    """The text of go-modules.txt."""
    modules = sorted({user for users in texts.values() for user in users if user != STANDARD})
    out = [
        "Licenses of the Go modules in Tern's tailnet library",
        '',
        'The license files of the Go standard library and of the modules (%d) that' % len(modules),
        'libstencil_tailnet.so links, as the module cache holds them, by',
        'tools/tailnet/notices.py.',
    ]
    for text, users in sorted(texts.items(), key=lambda entry: (sorted(entry[1]), entry[0])):
        used = textwrap.fill(
            'Used by: ' + ', '.join(sorted(users)),
            width=79,
            subsequent_indent='  ',
            break_long_words=False,
            break_on_hyphens=False,
        )
        out += ['', RULE, used, '', text]
    return '\n'.join(out) + '\n'


def splice(notices: str, body: str) -> str:
    """THIRD-PARTY-NOTICES.txt with the body of go-modules.txt's block replaced."""
    start = notices.find(BLOCK)
    if start < 0:
        fail('THIRD-PARTY-NOTICES.txt has no "SOURCE NOTICE: tools/android/licenses/go-modules.txt" block')
    begin = start + len(BLOCK)
    following = notices.find(f'{RULE}\nSOURCE NOTICE: ', begin)
    end = len(notices) if following < 0 else following
    return notices[:begin] + body.rstrip('\n') + '\n\n' + notices[end:]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--check', action='store_true', help='fail when the files are not up to date, writing nothing')
    args = parser.parse_args()
    body = render(collect())
    wanted = {LICENSES: body, NOTICES: splice(NOTICES.read_text(), body)}
    stale = [path for path, text in wanted.items() if not path.exists() or path.read_text() != text]
    if args.check:
        if stale:
            names = ', '.join(str(path.relative_to(ROOT)) for path in stale)
            fail(f'out of date: {names}; run: uv run tools/tailnet/notices.py')
        return
    for path in stale:
        path.write_text(wanted[path])
        print(path.relative_to(ROOT))


if __name__ == '__main__':
    main()
