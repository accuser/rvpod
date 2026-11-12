#!/usr/bin/env python3
"""Writes guest/alpine.lock: the Alpine riscv64 files the guest userland is
built from, pinned by SHA-256.

    scripts/alpine-lock.py            # regenerate guest/alpine.lock

The userland is Alpine's minirootfs plus the packages named in
guest/packages and everything they depend on, minus what the minirootfs
already has. This tool resolves that set from the repository's APKINDEX
and records each file's hash. scripts/build-linux.sh then needs only the
lock: it downloads, verifies and extracts, and never runs anything it
downloaded.

Nothing is pinned on trust. Before writing the lock, this tool checks the
same chain of signatures `apk` itself relies on:

1. the minirootfs against its detached GPG signature, made by Alpine's
   release key (Natanael Copa, fingerprint pinned below and published on
   https://alpinelinux.org/downloads/);
2. each APKINDEX against its RSA signature, using the repository keys from
   the now-verified minirootfs (etc/apk/keys);
3. each package's control segment against the APKINDEX `C:` checksum and
   the package's own RSA signature, and its file data against the
   `datahash` in that control segment.

Needs gpg, gpgv and openssl on the host.

Alpine keeps only the latest build of each package in a stable branch, so
a lock goes stale when a package is updated. The build then fails on a
404 or a hash mismatch; rerun this tool to refresh it.
"""

import base64
import hashlib
import io
import re
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zlib
from pathlib import Path

MIRROR = "https://dl-cdn.alpinelinux.org/alpine"
BRANCH = "v3.24"
RELEASE = "3.24.4"
ARCH = "riscv64"
REPOS = ["main", "community"]

# Alpine's release signing key, as https://alpinelinux.org/downloads/ lists it.
RELEASE_KEY_URL = "https://alpinelinux.org/keys/ncopa.asc"
RELEASE_KEY_FINGERPRINT = "0482D84022F52DF1C4E7CD43293ACD0907D9495A"

ROOT = Path(__file__).resolve().parent.parent
PACKAGES = ROOT / "guest" / "packages"
LOCK = ROOT / "guest" / "alpine.lock"


def fetch(url):
    with urllib.request.urlopen(url, timeout=120) as response:
        return response.read()


def fail(message):
    sys.exit(f"alpine-lock: {message}")


def gzip_members(blob):
    """Splits concatenated gzip streams into (compressed, decompressed) pairs."""
    members = []
    pos = 0
    while pos < len(blob):
        stream = zlib.decompressobj(31)
        try:
            data = stream.decompress(blob[pos:])
        except zlib.error as error:
            fail(f"corrupt gzip stream: {error}")
        if not stream.eof:
            fail("truncated gzip stream")
        size = len(blob) - pos - len(stream.unused_data)
        members.append((blob[pos : pos + size], data))
        pos += size
    return members


def tar_files(raw):
    """The regular files in an uncompressed tar segment. Alpine's segments
    have no end-of-archive marker, so one is supplied."""
    with tarfile.open(fileobj=io.BytesIO(raw + b"\0" * 1024)) as tar:
        return {m.name: tar.extractfile(m).read() for m in tar if m.isfile()}


def verify_release_signature(tarball, signature):
    """Checks the minirootfs against Alpine's release key (step 1)."""
    with tempfile.TemporaryDirectory() as home:
        keyring = Path(home) / "alpine.kbx"
        subprocess.run(
            ["gpg", "--homedir", home, "--no-default-keyring", "--keyring", keyring,
             "--import", "--quiet"],
            input=fetch(RELEASE_KEY_URL), check=True, capture_output=True,
        )
        (Path(home) / "file").write_bytes(tarball)
        (Path(home) / "file.asc").write_bytes(signature)
        result = subprocess.run(
            ["gpgv", "--homedir", home, "--keyring", keyring, "--status-fd", "1",
             Path(home) / "file.asc", Path(home) / "file"],
            capture_output=True, text=True,
        )
    # VALIDSIG <signing key fingerprint> ... <primary key fingerprint>
    for line in result.stdout.splitlines():
        fields = line.split()
        if fields[:2] == ["[GNUPG:]", "VALIDSIG"] and fields[-1] == RELEASE_KEY_FINGERPRINT:
            return
    fail("the minirootfs is not signed by Alpine's release key")


def verify_rsa(keys, signature_member, signed):
    """Checks an apk-style RSA signature segment over `signed` (step 2/3)."""
    (name, signature), = tar_files(signature_member).items()
    key = keys.get(name.removeprefix(".SIGN.RSA."))
    if key is None:
        fail(f"signed with unknown key {name}")
    with tempfile.TemporaryDirectory() as tmp:
        paths = [Path(tmp) / n for n in ("key.pub", "sig", "data")]
        for path, content in zip(paths, (key, signature, signed)):
            path.write_bytes(content)
        result = subprocess.run(
            ["openssl", "dgst", "-sha1", "-verify", paths[0], "-signature", paths[1], paths[2]],
            capture_output=True, text=True,
        )
    if result.stdout.strip() != "Verified OK":
        fail(f"bad RSA signature ({name})")


def parse_index(text):
    """Yields one dict per package record in an APKINDEX."""
    for block in text.split("\n\n"):
        record = {}
        for line in block.splitlines():
            if len(line) > 2 and line[1] == ":":
                record.setdefault(line[0], line[2:])
        if "P" in record:
            yield record


def verify_package(keys, record, blob):
    """Checks a package against its index record (step 3)."""
    members = gzip_members(blob)
    if len(members) != 3:
        fail(f"{record['P']}: expected signature, control and data segments")
    (_, signature_tar), (control, control_tar), (data, _) = members
    verify_rsa(keys, signature_tar, control)
    checksum = "Q1" + base64.b64encode(hashlib.sha1(control).digest()).decode()
    if record.get("C") != checksum:
        fail(f"{record['P']}: control segment does not match the APKINDEX")
    info = tar_files(control_tar)[".PKGINFO"].decode()
    datahash = next(
        (line.split("=", 1)[1].strip() for line in info.splitlines()
         if line.startswith("datahash")),
        None,
    )
    if datahash != hashlib.sha256(data).hexdigest():
        fail(f"{record['P']}: file data does not match its datahash")


def bare(token):
    """A dependency or provide without its version constraint."""
    return re.split(r"[=<>~]", token, maxsplit=1)[0]


def main():
    # Step 1: the minirootfs, and the repository keys it carries.
    minirootfs = f"alpine-minirootfs-{RELEASE}-{ARCH}.tar.gz"
    rootfs_path = f"{BRANCH}/releases/{ARCH}/{minirootfs}"
    rootfs = fetch(f"{MIRROR}/{rootfs_path}")
    verify_release_signature(rootfs, fetch(f"{MIRROR}/{rootfs_path}.asc"))
    keys = {}
    installed = set()
    with tarfile.open(fileobj=io.BytesIO(rootfs)) as tar:
        for member in tar:
            if member.isfile() and member.name.startswith("./etc/apk/keys/"):
                keys[Path(member.name).name] = tar.extractfile(member).read()
        installed_db = tar.extractfile("./lib/apk/db/installed").read().decode()
    for line in installed_db.splitlines():
        if line.startswith("P:"):
            installed.add(line[2:])
        elif line.startswith("p:"):
            installed.update(bare(p) for p in line[2:].split())

    # Step 2: the signed indexes.
    index = {}  # package name -> (repo, record)
    providers = {}  # provided name -> [package names]
    for repo in REPOS:
        members = gzip_members(fetch(f"{MIRROR}/{BRANCH}/{repo}/{ARCH}/APKINDEX.tar.gz"))
        verify_rsa(keys, members[0][1], members[1][0])
        text = tar_files(members[1][1])["APKINDEX"].decode()
        for record in parse_index(text):
            name = record["P"]
            index.setdefault(name, (repo, record))
            for provide in record.get("p", "").split():
                providers.setdefault(bare(provide), []).append(name)

    wanted = [
        line.strip()
        for line in PACKAGES.read_text().splitlines()
        if line.strip() and not line.startswith("#")
    ]
    chosen = {}
    queue = list(wanted)
    while queue:
        dep = bare(queue.pop())
        if dep.startswith("!") or dep in installed or dep in chosen:
            continue
        name = dep if dep in index else None
        if name is None:
            candidates = providers.get(dep, [])
            if not candidates:
                fail(f"nothing provides {dep}")
            name = sorted(candidates)[0]
        if name in installed or name in chosen:
            continue
        repo, record = index[name]
        chosen[name] = (repo, record)
        queue.extend(record.get("D", "").split())

    lines = [
        "# Generated by scripts/alpine-lock.py from guest/packages; do not edit.",
        f"# Alpine {RELEASE} ({BRANCH}), {ARCH}. Every file below was verified",
        "# against Alpine's signatures before its hash was recorded.",
        "# kind  path-under-the-mirror  sha256",
        f"rootfs {rootfs_path} {hashlib.sha256(rootfs).hexdigest()}",
    ]
    # Step 3: each package.
    for name in sorted(chosen):
        repo, record = chosen[name]
        path = f"{BRANCH}/{repo}/{ARCH}/{name}-{record['V']}.apk"
        blob = fetch(f"{MIRROR}/{path}")
        verify_package(keys, record, blob)
        lines.append(f"apk {path} {hashlib.sha256(blob).hexdigest()}")
        print(f"  {name} {record['V']}: verified", file=sys.stderr)
    LOCK.write_text("\n".join(lines) + "\n")
    print(f"wrote {LOCK.relative_to(ROOT)}: minirootfs and {len(chosen)} packages", file=sys.stderr)


if __name__ == "__main__":
    main()
