#!/usr/bin/env python3
"""Select the official HTTPS archive for the Ubuntu 24.04 Native Apps job."""

from pathlib import Path
import re
import sys


ARCHIVE = "https://archive.ubuntu.com/ubuntu/"
KEY = "/usr/share/keyrings/ubuntu-archive-keyring.gpg"
ROUTE = re.compile(
    r"mirror\+file:/etc/apt/apt-mirrors\.txt|"
    r"https?://(?:[a-z0-9-]+\.ec2\.)?archive\.ubuntu\.com/ubuntu/?"
)
SUITES = {"noble", "noble-updates", "noble-backports", "noble-security"}


def select_archive(source):
    # Preserve stanza separators, fields, order and any separate security stanza.
    sections = re.split(r"(\n[ \t]*\n)", source)
    edited = 0
    for index in range(0, len(sections), 2):
        section = sections[index]
        uris = list(re.finditer(r"(?m)^URIs:[ \t]*([^\n]+)$", section))
        if not any(ROUTE.fullmatch(uri[1].strip()) for uri in uris):
            continue
        if len(uris) != 1:
            raise ValueError("unexpected Native Apps Ubuntu archive URIs")
        uri = uris[0]
        if re.match(r"\n[ \t]+[^ \t\n]", section[uri.end():]):
            raise ValueError("folded archive URI not supported")
        keys = re.findall(r"(?m)^Signed-By:[ \t]*([^\n]+)$", section)
        suites = re.findall(r"(?m)^Suites:[ \t]*([^\n]+)$", section)
        types = re.findall(r"(?m)^Types:[ \t]*([^\n]+)$", section)
        if len(suites) == 1 and suites[0].split() == ["noble-security"]:
            continue  # Preserve a separately configured security source.
        if (
            keys != [KEY]
            or types != ["deb"]
            or len(suites) != 1
            or not set(suites[0].split()) <= SUITES
            or not set(suites[0].split()).intersection({"noble", "noble-updates", "noble-backports"})
            or re.search(r"(?im)^(Trusted|Allow-Insecure|Allow-Weak|Allow-Downgrade-To-Insecure):", section)
        ):
            raise ValueError("unexpected Ubuntu 24.04 Native Apps archive stanza")
        sections[index] = section[:uri.start()] + f"URIs: {ARCHIVE}" + section[uri.end():]
        edited += 1
    if edited != 1:
        raise ValueError("expected one Ubuntu 24.04 main archive stanza")
    return "".join(sections)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: ci-native-ubuntu-source.py RUNNER_SOURCES")
    try:
        print(select_archive(Path(sys.argv[1]).read_text()), end="")
    except (OSError, ValueError) as error:
        sys.exit(str(error))
