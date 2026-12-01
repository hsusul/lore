"""Build offline prompt-recall assets in a disposable, already-indexed vault.

Usage: python3 scripts/prepare-recall-experiment.py VAULT glove-twitter-25.gz
The Gensim distribution of Stanford's GloVe Twitter 25d (PDDL) is supplied
locally. The first 50,000 frequency-ranked entries bound the candidate size.
Both tokenizers split on non-ASCII letters, lowercase, and mean-pool.
"""
import gzip
import hashlib
import math
import os
from pathlib import Path
import re
import sqlite3
import struct
import sys
import tempfile

DIGEST = "63877d71151688baf6f31d5437374f637f737a5e100e12150a5bd61a9f273c3f"
MODEL = "glove-twitter-25:" + DIGEST + ":50000:ascii-mean-v1"
PACK = struct.Struct("<25f")


def prepare(vault, asset):
    digest = hashlib.sha256()
    with asset.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    if digest.hexdigest() != DIGEST:
        raise ValueError("unexpected GloVe asset digest")
    directory = vault / ".lore"
    source = sqlite3.connect((directory / "index.db").as_uri() + "?mode=ro", uri=True)
    fd, tmp = tempfile.mkstemp(dir=directory, prefix=".recall-experiment-")
    os.close(fd)
    try:
        db = sqlite3.connect(tmp)
        with db, gzip.open(asset, "rt", encoding="utf-8") as data:
            db.executescript("CREATE TABLE words(word TEXT PRIMARY KEY, vector BLOB);"
                             "CREATE TABLE note_vectors(path TEXT PRIMARY KEY, vector BLOB);"
                             "CREATE TABLE metadata(fingerprint TEXT, model TEXT, version INTEGER);")
            if next(data).split() != ["1193514", "25"]:
                raise ValueError("unexpected vector dimensions")
            for index, line in enumerate(data):
                if index == 50000:
                    break
                term, *values = line.split()
                if re.fullmatch(r"[a-z]+", term):
                    db.execute("INSERT INTO words VALUES (?,?)", (term, PACK.pack(*map(float, values))))
            source.execute("BEGIN")
            stamp, = source.execute("SELECT value FROM meta WHERE key='fingerprint'").fetchone()
            for path, lesson in source.execute("SELECT path,lesson FROM notes WHERE status='active'"):
                total = [0.0] * 25
                for word in re.findall("[a-zA-Z]+", lesson):
                    row = db.execute("SELECT vector FROM words WHERE word=?", (word.lower(),)).fetchone()
                    if row:
                        total = [a+b for a, b in zip(total, PACK.unpack(row[0]))]
                norm = math.sqrt(sum(x*x for x in total)) or 1
                db.execute("INSERT INTO note_vectors VALUES (?,?)", (path, PACK.pack(*(x/norm for x in total))))
            db.execute("INSERT INTO metadata VALUES (?,?,1)", (stamp, MODEL))
        db.close()
        os.replace(tmp, directory / "recall-experiment.db")
    finally:
        source.close()
        Path(tmp).unlink(missing_ok=True)
    return MODEL


if __name__ == "__main__":
    print(prepare(Path(sys.argv[1]).resolve(), Path(sys.argv[2])))
