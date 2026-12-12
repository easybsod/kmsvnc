#!/usr/bin/env python3
"""Check Git publication inputs and tarballs without extracting or logging data."""
import argparse
import hashlib
import ipaddress
import re
import subprocess
import sys
import tarfile
from pathlib import Path


class Blocked(Exception):
    pass


def git(*args):
    return subprocess.check_output(["git", "--no-replace-objects", *args], stderr=subprocess.PIPE)


def check_path(path):
    parts = path.casefold().split("/")
    private = {"", ".", "..", ".git", "agents.md", "confs", "docs", "target", "out", "dist", "deployment.local"}
    if any(p in private for p in parts) or "\\" in path or any(ord(ch) < 32 for ch in path):
        raise Blocked("unsafe or private path")
    name = parts[-1]
    if (name == ".env" or name.startswith(".env.") and name != ".env.example"
            or name.startswith(("id_rsa", "id_ed25519"))
            or any(p.endswith((".local", ".local.conf")) for p in parts)
            or name.endswith((".pem", ".key", ".p12", ".pfx", ".log", ".pcap", ".pcapng", ".har", ".bak"))
            or re.search(r"chatgpt[-_ ]history|(?:implementation|production)[-_ ](?:notes|review|log)|local[-_ ]setup|customizations\.md", name)):
        raise Blocked("private configuration, credential or record path")


CONTENT_RULES = {
    "private key": rb"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----",
    "credential token": rb"(?:gh[pousr]_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|sk-(?:proj-)?[A-Za-z0-9_-]{24,})",
    "URL credentials": rb"(?i)(?:https?|rtsp|rtmp|srt)://[^\s/:<>\x22\x27]+:[^\s/@<>\x22\x27]+@",
    "user-directory path": rb"/(?:home|Users)/[a-zA-Z0-9_][a-zA-Z0-9_.-]*/",
    "local hostname suffix": rb"(?i)\b[a-z0-9][a-z0-9.-]*\.(?:localdomain|internal|lan)\b",
    "private note reference": rb"(?i)(?:chatgpt[-_]history|local[-_]setup\.md|customizations\.md|deployment\.local/)",
    "literal CLI password": rb"(?i)(?:^|\s)--password(?:=|\s+)[\x22\x27]?(?:[0-9]{3,}|[a-zA-Z0-9_]+[!@#$%^&*][a-zA-Z0-9_!@#$%^&*]*)",
}
PRIVATE_NETWORKS = tuple(ipaddress.IPv4Network(pair) for pair in (
    (0x0A000000, 8), (0xAC100000, 12), (0xC0A80000, 16), (0x64400000, 10),
))
IP_LITERAL = re.compile(rb"(?<![\w.])(?:[0-9]{1,3}\.){3}[0-9]{1,3}(?![\w.])")


def check_content(data):
    for label, pattern in CONTENT_RULES.items():
        if re.search(pattern, data):
            raise Blocked(label)
    for match in IP_LITERAL.finditer(data):
        try:
            address = ipaddress.IPv4Address(match.group().decode("ascii"))
        except ValueError:
            continue
        if any(address in network for network in PRIVATE_NETWORKS):
            raise Blocked("private IPv4 literal")


def check_blob(oid, seen):
    if oid not in seen:
        data = git("cat-file", "blob", oid)
        check_content(data)
        seen.add(oid)


# Changing the portable unit requires explicit review rather than copying a
# running host's service over the public example.
UNIT_DIGEST = "8fb9960d69cbeb55787c4f268cd0347bbecc56377a84e8c2216b73cb31268aee"


def check_deployment_template(data):
    if hashlib.sha256(data).hexdigest() != UNIT_DIGEST:
        raise Blocked("deployment unit differs from the reviewed public template")


def tree(ref):
    entries = {}
    for item in git("ls-tree", "-rz", ref).split(b"\0"):
        if not item:
            continue
        metadata, raw_path = item.split(b"\t", 1)
        mode, kind, oid = metadata.decode("ascii").split()
        path = raw_path.decode("utf-8")
        check_path(path)
        if path.casefold().startswith("deploy/") and path not in {"deploy/README.md", "deploy/kmsvnc.service"}:
            raise Blocked("only the generic deployment examples may be published")
        if kind != "blob" or mode not in {"100644", "100755"}:
            raise Blocked("non-regular entry in public tree")
        if path == "deploy/kmsvnc.service":
            check_deployment_template(git("cat-file", "blob", oid))
        entries[path] = oid
    return entries


def index():
    seen = set()
    for item in git("ls-files", "--stage", "-z").split(b"\0"):
        if not item:
            continue
        meta, raw_path = item.split(b"\t", 1)
        mode, oid, stage = meta.decode("ascii").split()
        check_path(raw_path.decode("utf-8"))
        if stage != "0" or mode not in {"100644", "100755"}:
            raise Blocked("unmerged or non-regular index entry")
        check_blob(oid, seen)


def commit(ref):
    return git("rev-parse", "--verify", "--end-of-options", ref + "^{commit}").strip().decode("ascii")


def history(base, refs):
    if (git("rev-parse", "--is-shallow-repository").strip() != b"false"
            or Path(git("rev-parse", "--git-path", "info/grafts").decode().strip()).exists()):
        raise Blocked("complete, ungrafted history required")
    base = commit(base)
    tips = [commit(ref) for ref in refs]
    downstream = set()
    for tip in tips:
        git("merge-base", "--is-ancestor", base, tip)
        if git("rev-list", "--merges", f"{base}..{tip}").strip():
            raise Blocked("downstream must be a linear patch stack on the approved upstream base")
        downstream.update(git("rev-list", f"{base}..{tip}").decode().splitlines())
    seen = set()
    for revision in git("rev-list", *tips, "--").decode().splitlines():
        try:
            for oid in tree(revision).values():
                check_blob(oid, seen)
            if revision in downstream:
                check_content(git("cat-file", "commit", revision))
                identities = git("show", "-s", "--format=%an <%ae>%n%cn <%ce>", revision).decode().splitlines()
                if identities != ["kmsvnc downstream contributors <noreply@users.noreply.github.com>"] * 2:
                    raise Blocked("unapproved downstream author/committer identity")
        except Blocked as exc:
            raise Blocked(f"commit {revision[:12]}: {exc}") from None


def check_tar(filename, ref=None):
    wanted = tree(commit(ref)) if ref else {"kmsvnc": None, "LICENSE": None}
    license_data = None if ref else git("show", "HEAD:LICENSE")
    object_format = git("rev-parse", "--show-object-format").strip().decode("ascii")
    found = set()
    with tarfile.open(filename, "r:*") as archive:
        allowed_headers = {"comment": commit(ref)} if ref else {}
        for entry in archive:
            path = entry.name
            check_path(path)
            if (entry.uid or entry.gid or entry.uname not in {"", "root"}
                    or entry.gname not in {"", "root"}
                    or any(allowed_headers.get(key) != value for key, value in entry.pax_headers.items())):
                raise Blocked("unexpected archive owner or extended metadata")
            if ref and entry.isdir() and any(p.startswith(path + "/") for p in wanted):
                continue
            if not entry.isfile() or path not in wanted or path in found:
                raise Blocked("unexpected, duplicate or non-regular archive member")
            if entry.size > 64 * 1024 * 1024:
                raise Blocked("oversized archive member")
            found.add(path)
            data = archive.extractfile(entry).read()
            check_content(data)
            if ref:
                digest = hashlib.new(object_format, f"blob {len(data)}\0".encode() + data).hexdigest()
                if digest != wanted[path]:
                    raise Blocked("archive contents differ from the audited Git tree")
            elif path == "LICENSE" and data != license_data:
                raise Blocked("archive license differs from the Git tree")
            elif path == "kmsvnc" and not data.startswith(b"\x7fELF"):
                raise Blocked("archive executable is not ELF")
    if found != set(wanted):
        raise Blocked("missing archive members")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("index")
    lineage = commands.add_parser("history")
    lineage.add_argument("base")
    lineage.add_argument("refs", nargs="+")
    source = commands.add_parser("source")
    source.add_argument("ref")
    source.add_argument("archive")
    binary = commands.add_parser("binary")
    binary.add_argument("archives", nargs="+")
    args = parser.parse_args()
    if args.command == "index":
        index()
    elif args.command == "history":
        history(args.base, args.refs)
    elif args.command == "source":
        check_tar(args.archive, args.ref)
    else:
        for archive in args.archives:
            check_tar(archive)
    print("Publication check passed.")


if __name__ == "__main__":
    try:
        main()
    except Blocked as exc:
        sys.exit(f"Publication blocked: {exc}.")
    except (OSError, ValueError, subprocess.CalledProcessError, tarfile.TarError):
        sys.exit("Publication blocked: could not complete the audit.")
