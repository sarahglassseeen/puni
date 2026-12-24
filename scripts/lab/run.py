"""Runs the agent on the tasks of tasks.py, many at once, and checks the results.

    cargo build -p punibot-core --example agent_lab
    python scripts/lab/run.py --config <config.json> --out <folder> [--only a,b] [--runs 2] [--jobs 6] [--set tools.coding.verify=false]

`--config` is a PUNI config.json with a model that answers; it is copied into a
scratch data folder for every run and deleted with it, so nothing real is
touched. Every run costs what the model costs. The reports (what was called,
what came back) stay in `--out`; `table.json` has one row per run.
"""
import argparse
import concurrent.futures as cf
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).parent))
from tasks import TASKS  # noqa: E402

HERE = Path(__file__).resolve()
EXE = HERE.parents[2] / "target/debug/examples/agent_lab.exe"


def writable(remove, path, _):
    """Git keeps its objects read-only, and Windows then refuses to delete them."""
    try:
        os.chmod(path, 0o700)
        remove(path)
    except OSError:
        pass


def one(name, n, a, cfg):
    t = TASKS[name]
    root = Path(tempfile.mkdtemp(prefix=f"lab-{name}-", dir=a.scratch))
    row = {"task": name, "run": n}
    try:
        home, ws = root / "home", root / "work"
        home.mkdir()
        ws.mkdir()
        (home / "config.json").write_text(json.dumps(cfg), "utf-8")
        if t["rules"]:
            (home / "RULES.md").write_text(t["rules"], "utf-8")
        for rel, text in t["files"].items():
            p = ws / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(text.encode("utf-8"))
        if t["setup"]:
            t["setup"](ws)
        prompts = []
        for i, text in enumerate(t["prompts"]):
            p = root / f"prompt{i}.txt"
            p.write_text(text, "utf-8")
            prompts.append(str(p))
        out = Path(a.out) / f"{name}-{n}.json"
        began = time.time()
        try:
            # The lab stops by itself and writes what it was at; the time limit here is for a lab that hangs.
            p = subprocess.run([str(a.exe), str(ws), str(out), *prompts], env={**os.environ, "PUNIBOT_HOME": str(home), "LAB_SECS": str(t["secs"])}, capture_output=True, timeout=t["secs"] + 30)
        except subprocess.TimeoutExpired:
            return {**row, "ok": False, "why": f"not finished after {t['secs']} s", "secs": t["secs"]}
        row["secs"] = round(time.time() - began)
        if p.returncode or not out.exists():
            return {**row, "ok": False, "why": "the lab crashed: " + p.stderr.decode("utf-8", "replace")[-400:]}
        r = json.loads(out.read_text("utf-8"))
        errors = [s for s in r["steps"] if s["status"] == "error"]
        u = r["usage"]
        row |= {
            "requests": r["requests"],
            "steps": len(r["steps"]),
            "errors": len(errors),
            "asked": len(r["asked"]),
            "input": sum(x["input"] for x in u),
            "cached": sum(x["cached"] for x in u),
            "output": sum(x["output"] for x in u),
            "extra": {x["source"]: [x["calls"], x["input"], x["output"]] for x in u if x["source"] != "user"},
            "failure": r["turns"][-1]["failure"],
        }
        if r["turns"][-1]["outcome"] == "time is up":
            return {**row, "ok": False, "why": f"not finished after {t['secs']} s; still open: " + json.dumps(r["open"], ensure_ascii=False)[:300]}
        try:
            t["check"](ws, r)
            row |= {"ok": True, "why": ""}
        except Exception as e:  # noqa: BLE001 - any failure of a check is a failed task
            row |= {"ok": False, "why": f"{type(e).__name__}: {e}"[:700]}
        return row
    finally:
        # The copy of the settings holds a key: it goes first.
        (root / "home/config.json").unlink(missing_ok=True)
        shutil.rmtree(root, onerror=writable)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--config", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--exe", default=str(EXE))
    p.add_argument("--only", default="")
    p.add_argument("--runs", type=int, default=1)
    p.add_argument("--jobs", type=int, default=6)
    p.add_argument("--set", action="append", default=[], help="a.b.c=<json>: changes the copied settings")
    p.add_argument("--scratch", default=None)
    a = p.parse_args()
    Path(a.out).mkdir(parents=True, exist_ok=True)
    cfg = json.loads(Path(a.config).read_text("utf-8-sig"))
    for s in a.set:
        path, value = s.split("=", 1)
        at = cfg
        *up, last = path.split(".")
        for k in up:
            at = at.setdefault(k, {})
        try:
            at[last] = json.loads(value)
        except ValueError:
            at[last] = value
    names = [n for n in a.only.split(",") if n] or list(TASKS)
    jobs = [(n, i) for i in range(1, a.runs + 1) for n in names]
    rows = []
    with cf.ThreadPoolExecutor(a.jobs) as pool:
        for f in cf.as_completed([pool.submit(one, n, i, a, cfg) for n, i in jobs]):
            r = f.result()
            rows.append(r)
            print(f"{'ok  ' if r['ok'] else 'FAIL'} {r['task']:<12} {r.get('secs', 0):>4}s  req {r.get('requests', '-'):>3}  steps {r.get('steps', '-'):>3}  err {r.get('errors', '-'):>2}  in {r.get('input', 0):>8}  cached {r.get('cached', 0):>8}  out {r.get('output', 0):>6}  {r['why'].splitlines()[0][:150] if r['why'] else ''}", flush=True)
    rows.sort(key=lambda r: (names.index(r["task"]), r["run"]))
    Path(a.out, "table.json").write_text(json.dumps(rows, ensure_ascii=False, indent=1), "utf-8")
    good = [r for r in rows if r["ok"]]
    total = lambda k: sum(r.get(k) or 0 for r in rows)  # noqa: E731
    print(f"\n{len(good)}/{len(rows)} passed; requests {total('requests')}, steps {total('steps')}, failed steps {total('errors')}, input {total('input')}, cached {total('cached')}, output {total('output')}, {total('secs')} s of work")


if __name__ == "__main__":
    main()
