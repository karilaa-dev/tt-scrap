"""Materialize nine private, parentless Git snapshots for a new trial."""
import argparse
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import uuid

BASE = "d9ebe6fc4ee4298fd4b8c516d175bf375612bfde"
ROOT = Path(__file__).resolve().parents[1]


def git(*args, env=None):
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True, env=env).strip()


def prepare(destination):
    destination.mkdir(mode=0o700)
    shutil.copy(Path(__file__).with_name("worker.py"), destination / "worker.py")
    paths = git("ls-tree", "-r", "--name-only", BASE).splitlines()
    env = dict(os.environ, GIT_INDEX_FILE=str(destination / "index"))
    commits = {}
    for condition in "ABC":
        git("read-tree", BASE, env=env)
        for path in paths:
            if not path.endswith(".md") or condition == "A":
                continue
            if condition == "B" and path == "docs/tiktok-operation.md":
                continue
            git("update-index", "--force-remove", "--", path, env=env)
        tree = git("write-tree", env=env)
        commits[condition] = git("commit-tree", tree, "-m", "Repository snapshot")

    key = {}
    for _ in range(3):
        block = list(commits)
        random.SystemRandom().shuffle(block)
        for condition in block:
            handle = uuid.uuid4().hex[:10]
            run = destination / handle
            run.mkdir()
            repo = run / "snapshot.git"
            git("init", "-q", "--bare", repo)
            commit = commits[condition]
            pack = subprocess.check_output(
                ["git", "pack-objects", "--stdout", "--revs"],
                cwd=ROOT, input=(commit + "\n").encode(),
            )
            subprocess.run(["git", "--git-dir", repo, "index-pack", "--stdin"],
                           input=pack, stdout=subprocess.DEVNULL, check=True)
            git("--git-dir", repo, "update-ref", "HEAD", commit)
            key[handle] = condition
            print(handle)
    (destination / "key.json").write_text(json.dumps(key))
    (destination / "trees.json").write_text(json.dumps(commits))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("new_directory", type=Path)
    prepare(parser.parse_args().new_directory.resolve())
