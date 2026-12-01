"""Render the tap's lore.rb from checksummed release archives."""

import re
import sys
from pathlib import Path

tag, manifest = sys.argv[1:]
if not re.fullmatch(r"v[0-9]+(?:\.[0-9]+)+(?:[-+][0-9A-Za-z.-]+)?|build-[0-9a-f]{40}", tag):
    sys.exit("expected a version tag or a workflow build SHA")

base = f"https://github.com/hsusul/lore/releases/download/{tag}"
template = Path(__file__).with_name("lore.rb.in").read_text()
template = template.replace("@RELEASE@", base).replace("@TAG@", tag)
template = template.replace("@VERSION@", tag.removeprefix("v"))
digests = {}
for line in Path(manifest).read_text().splitlines():
    digest, filename = line.split()
    if filename in digests or not re.fullmatch(r"[0-9a-f]{64}", digest):
        sys.exit(f"invalid or duplicate checksum for {filename}")
    digests[filename] = digest

for target in ("aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-unknown-linux-gnu"):
    digest = digests[f"lorectl-{tag}-{target}.tar.gz"]
    template = template.replace(f"@{target}@", digest)
sys.stdout.write(template)
