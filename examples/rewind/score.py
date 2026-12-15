"""Check a recorded run against the old tree and later Git diffs. Never executes suggestions."""

from pathlib import Path
import json, re, sys, subprocess
from rewind import ROOT, CASES, REV, MODEL, tree, retrieve, sha, prompt


def git(repo, *args):
    return subprocess.check_output(["git", "-C", str(repo), *args]).decode("utf8")


def inspect(repo, files, out, mode):
    events = [json.loads(l) for l in (out / (mode + ".jsonl")).read_text().splitlines()]
    assert events[-1]["event"] == "complete"
    header = events[0]
    raw = "".join(e["text"] for e in events if e["event"] == "delta").strip()
    assert sha(raw.encode()) == events[-1]["sha256"]
    answers = json.loads(raw[raw.index("{") : raw.rindex("}") + 1])["cases"]
    assert [x["id"] for x in answers] == [x[0] for x in CASES]
    parts = list(files.items()) if mode == "full" else retrieve(files)
    assert sha(prompt(parts).encode()) == header["sha256"]
    usage = next(e for e in events if e["event"] == "usage")
    result = dict(
        header,
        included=sorted({p for p, _ in parts}),
        seconds=events[-1]["t"],
        usage=usage,
        cases=[],
        stream=[[e["t"], e["text"]] for e in events if e["event"] == "delta"],
    )
    targets = json.loads((ROOT / "targets.json").read_text("utf8"))
    for (num, name, issue), answer, (commit, path) in zip(
        CASES, answers, targets, strict=True
    ):
        assert git(repo, "rev-parse", commit + "^:" + path) == git(
            repo, "rev-parse", REV + ":" + path
        )
        diff = git(
            repo,
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--diff-algorithm=myers",
            "--unified=3",
            commit + "^",
            commit,
            "--",
            path,
        )
        changed = [
            [int(n), int(n) + int(c or 1) - 1]
            for n, c in re.findall(r"^@@ -(\d+),?(\d*) ", diff, re.M)
        ]
        f = answer["file"]
        q = answer["quote"].strip()
        lines = [
            n
            for n, line in enumerate(files.get(f, "").splitlines(), 1)
            if len(q) >= 12 and q in line
        ]
        visible = any(p == f and q in body for p, body in parts)
        matched = f == path
        overlap = (
            matched
            and visible
            and len(lines) == 1
            and any(a <= lines[0] <= b for a, b in changed)
        )
        other = answer["support_file"]
        sym = answer["support_symbol"]
        support = bool(
            other != f and sym and any(p == other and sym in body for p, body in parts)
        )
        needles = [
            "let ps_open =",
            'return Some(&["memory_search"])',
            "lifetime.on_release(move",
            "find_verify_root(start, boundary)",
            "root_uri: Some(root_uri.clone())",
        ]
        patch = next(
            line[1:].strip()
            for line in diff.splitlines()
            if line.startswith("+") and needles[int(num) - 1] in line
        )
        record = dict(
            answer,
            patch=patch,
            title=name,
            report=issue,
            expected=path,
            commit=commit,
            lines=lines[:5],
            cited=bool(lines and visible),
            matched=matched,
            overlap=overlap,
            support=support,
            hunks=changed,
        )
        result["cases"].append(record)
        print(
            mode,
            num,
            f,
            "target",
            matched,
            "quote",
            record["cited"],
            "diff",
            overlap,
            "support",
            support,
        )
    return result


def build(repo, out, dest):
    files = tree(repo)
    report = {mode: inspect(repo, files, out, mode) for mode in ["short", "full"]}
    report.update(model=MODEL, tree=[[p, len(v.encode())] for p, v in files.items()])
    dest.write_text(
        "window.REWIND = " + json.dumps(report, ensure_ascii=True, indent=1) + ";\n",
        encoding="utf8",
    )


if __name__ == "__main__":
    build(Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]))
